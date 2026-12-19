#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;
    use tempfile::tempdir;

    const ARC_AHEAD: &str = concat!(
        "Your branch have 1 more commits than 'arcadia/example'.\n",
        "  (use \"arc push\" to publish your local commits)\n",
    );
    const ARC_BEHIND: &str = concat!(
        "'arcadia/trunk' have 79502 more commits than your branch.\n",
        "Your branch can be fast-forwarded.\n",
        "  (use \"arc pull\" to update your local branch)\n",
    );
    const ARC_DIVERGED: &str = "Your branch and 'arcadia/example' have diverged,\n";

    fn arc_stub(dir: &Path) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir(&bin).expect("bin dir");
        let arc = bin.join("arc");
        fs::write(
            &arc,
            "#!/bin/sh\ncat \"$ARC_TEST_STDOUT_FILE\"\ncat \"$ARC_TEST_STDERR_FILE\" >&2\nexit \"$ARC_TEST_EXIT_CODE\"\n",
        )
        .expect("arc stub");
        let mut permissions = fs::metadata(&arc).expect("arc metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&arc, permissions).expect("arc executable");
        bin
    }

    fn run_rtk(args: &[&str], stdin: Option<&str>, arc_stdout: &str, arc_stderr: &str) -> Output {
        run_rtk_bytes(
            args,
            stdin.map(str::as_bytes),
            arc_stdout.as_bytes(),
            arc_stderr.as_bytes(),
        )
    }

    fn run_rtk_bytes(
        args: &[&str],
        stdin: Option<&[u8]>,
        arc_stdout: &[u8],
        arc_stderr: &[u8],
    ) -> Output {
        let dir = tempdir().expect("temp dir");
        run_rtk_fixture(dir.path(), args, stdin, arc_stdout, arc_stderr, 0, false)
    }

    fn run_rtk_fixture(
        dir: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
        arc_stdout: &[u8],
        arc_stderr: &[u8],
        exit_code: i32,
        tee_always: bool,
    ) -> Output {
        spawn_rtk_fixture(
            dir, args, stdin, arc_stdout, arc_stderr, exit_code, tee_always,
        )
        .wait_with_output()
        .expect("rtk output")
    }

    fn spawn_rtk_fixture(
        dir: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
        arc_stdout: &[u8],
        arc_stderr: &[u8],
        exit_code: i32,
        tee_always: bool,
    ) -> Child {
        let bin = arc_stub(dir);
        let stdout_file = dir.join("arc.stdout");
        let stderr_file = dir.join("arc.stderr");
        fs::write(&stdout_file, arc_stdout).expect("arc stdout");
        fs::write(&stderr_file, arc_stderr).expect("arc stderr");
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&inherited_path));
        let path = std::env::join_paths(paths).expect("PATH");

        let config_root = if cfg!(target_os = "macos") {
            dir.join("Library/Application Support")
        } else {
            dir.join(".config")
        };
        if tee_always {
            let config_dir = config_root.join("rtk");
            fs::create_dir_all(&config_dir).expect("create isolated config directory");
            fs::write(
                config_dir.join("config.toml"),
                "[tee]\nenabled = true\nmode = \"always\"\nmax_files = 20\nmax_file_size = 1048576\n",
            )
            .expect("write isolated tee config");
        }

        let mut command = Command::new(env!("CARGO_BIN_EXE_rtk"));
        command
            .args(args)
            .current_dir(dir)
            .env("PATH", path)
            .env("ARC_TEST_STDOUT_FILE", stdout_file)
            .env("ARC_TEST_STDERR_FILE", stderr_file)
            .env("ARC_TEST_EXIT_CODE", exit_code.to_string())
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", config_root)
            .env("RTK_DB_PATH", dir.join("history.db"))
            .env("RTK_TELEMETRY_DISABLED", "1")
            .env("RTK_TEE", if tee_always { "1" } else { "0" })
            .env("RTK_TEE_DIR", dir.join("tee"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().expect("rtk process");
        if let Some(input) = stdin {
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(input)
                .expect("write stdin");
        }
        child
    }

    #[test]
    fn arc_status_clean_keeps_native_tracking_output() {
        let raw = "On branch trunk\nYour branch is up-to-date with 'arcadia/users/me/trunk'.\nnothing to commit, working directory clean\n";
        let output = run_rtk(&["arc", "status"], None, raw, "");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), raw);
    }

    #[test]
    fn arc_status_compacted_dirty_output_ends_in_one_lf() {
        let raw =
            "On branch trunk\nChanges not staged for commit:\n     modified:    path/file.txt\n";
        let output = run_rtk(&["arc", "status"], None, raw, "");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"* trunk\n M path/file.txt\n");
    }

    #[test]
    fn arc_status_compacts_dirty_paths_with_native_tracking() {
        let inventory = concat!(
            "\nChanges to be committed:\n",
            "  (use \"arc reset HEAD <file>...\" to unstage)\n",
            "     new file:    path/staged.txt\n",
            "\nChanges not staged for commit:\n",
            "  (use \"arc add/rm <file>...\" to update what will be committed)\n",
            "  (use \"arc checkout <file>...\" to discard changes in working directory)\n",
            "     modified:    path/file.txt\n",
            "\nUnmerged paths:\n",
            "  (use \"arc add <file>...\" to mark resolution)\n",
            "     both modified:   path/conflict.txt\n",
            "\nUntracked files:\n",
            "  (use \"arc add <file>...\" to include in what will be committed)\n",
            "    path/new.txt\n",
        );
        let diverged =
            format!("{ARC_DIVERGED}and have 393 and 2 different commit each, respectively.\n");
        let diverged_plural = diverged.replace("different commit ", "different commits ");
        for tracking in [ARC_AHEAD, ARC_BEHIND, &diverged, &diverged_plural] {
            let raw = format!("On branch topic\n{tracking}{inventory}");
            let output = run_rtk(&["arc", "status"], None, &raw, "");
            assert!(output.status.success());
            assert_eq!(
                output.stdout,
                format!(
                    "* topic\n{tracking}A  path/staged.txt\n M path/file.txt\nUU path/conflict.txt\n?? path/new.txt\n"
                )
                .as_bytes(),
            );
        }
    }

    #[test]
    fn arc_status_keeps_unknown_or_misplaced_advice_after_native_tracking() {
        for inventory in [
            "    new.txt\n  (use \"arc pull\" only after confirming warning: would overwrite changes)\n",
            "    new.txt\n  (use \"arc push\" to publish your local commits)\n",
            "  (use \"arc add <file>...\" to mark resolution)\n    new.txt\n",
            "    new.txt\n  (use \"arc add <file>...\" to include in what will be committed)\n",
        ] {
            let raw = format!("On branch topic\n{ARC_AHEAD}Untracked files:\n{inventory}");
            let output = run_rtk(&["arc", "status"], None, &raw, "");
            assert!(output.status.success());
            assert_eq!(output.stdout, raw.as_bytes());
        }
    }

    #[test]
    fn arc_status_keeps_clean_or_unrecognized_native_tracking_output() {
        let clean =
            format!("On branch topic\n{ARC_BEHIND}\nnothing to commit, working directory clean");
        let output = run_rtk(&["arc", "status"], None, &clean, "");
        assert!(output.status.success());
        assert_eq!(output.stdout, clean.as_bytes());

        for tracking in [
            ARC_AHEAD.replace("1 more", "one more"),
            ARC_AHEAD.lines().next().expect("ahead header").to_owned() + "\n",
            ARC_BEHIND.replace("arc pull", "arc fetch"),
            format!("{ARC_DIVERGED}and have 3 different commits.\n"),
            format!("{ARC_AHEAD}{ARC_BEHIND}"),
            format!("{ARC_AHEAD}On branch other\n"),
            format!("{ARC_AHEAD}warning: stale tracking information\n"),
        ] {
            let raw = format!("On branch topic\n{tracking}\nUntracked files:\n    path/new.txt\n");
            let output = run_rtk(&["arc", "status"], None, &raw, "");
            assert!(output.status.success());
            assert_eq!(output.stdout, raw.as_bytes());
        }
    }

    #[test]
    fn arc_status_fallback_preserves_native_line_endings() {
        let raw =
            b"On branch trunk\r\nChanges not staged for commit:\r\n     modified:   path/file.txt";
        let output = run_rtk_bytes(&["arc", "status"], None, raw, b"");
        assert!(output.status.success());
        assert_eq!(output.stdout, raw);
    }

    #[test]
    fn arc_status_fallback_preserves_non_utf8_stdout() {
        let stdout = b"On branch trunk\r\nUntracked files:\r\n    bad\xffname.txt";
        let output = run_rtk_bytes(&["arc", "status"], None, stdout, b"");
        assert!(output.status.success());
        assert_eq!(output.stdout, stdout);
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn arc_status_fallback_preserves_binary_streams_and_failure_exit_code() {
        let dir = tempdir().expect("temp dir");
        let stdout = b"stdout\xff\r\n";
        let stderr = b"stderr\xfd";
        let output = run_rtk_fixture(
            dir.path(),
            &["arc", "status"],
            None,
            stdout,
            stderr,
            23,
            false,
        );
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(output.stdout, stdout);
        assert_eq!(output.stderr, stderr);
    }

    #[test]
    fn arc_status_fallback_forwards_oversized_streams_in_full() {
        let mut stdout = b"On branch trunk\nUntracked files:\n    ".to_vec();
        stdout.resize(10 * 1024 * 1024, b'a');
        stdout.extend_from_slice(b"\xff\r\n");
        let mut stderr = vec![b'x'; 10 * 1024 * 1024];
        stderr.extend_from_slice(b"\xfdbad");
        let output = run_rtk_bytes(&["arc", "status"], None, &stdout, &stderr);
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), stdout.len());
        assert_eq!(output.stderr.len(), stderr.len());
        assert!(output.stdout == stdout);
        assert!(output.stderr == stderr);
    }

    #[test]
    fn arc_status_in_memory_stdout_does_not_block_stderr() {
        let large = vec![b'x'; 4 * 1024 * 1024];
        let small = b"diagnostic";
        assert_small_stream_arrives_first(&large, small, false);
    }

    #[test]
    fn arc_status_in_memory_stderr_does_not_block_stdout() {
        let large = vec![b'x'; 4 * 1024 * 1024];
        let small = b"branch status";
        assert_small_stream_arrives_first(small, &large, true);
    }

    #[test]
    fn arc_status_oversized_stdout_does_not_block_stderr() {
        let large = vec![b'x'; 10 * 1024 * 1024 + 1];
        let small = b"diagnostic";
        assert_small_stream_arrives_first(&large, small, false);
    }

    #[test]
    fn arc_status_oversized_stderr_does_not_block_stdout() {
        let large = vec![b'x'; 10 * 1024 * 1024 + 1];
        let small = b"branch status";
        assert_small_stream_arrives_first(small, &large, true);
    }

    fn assert_small_stream_arrives_first(stdout: &[u8], stderr: &[u8], stdout_first: bool) {
        let dir = tempdir().expect("temp dir");
        let mut child = spawn_rtk_fixture(
            dir.path(),
            &["arc", "status"],
            None,
            stdout,
            stderr,
            0,
            false,
        );
        let (mut reader, small, large): (Box<dyn Read + Send>, &[u8], &[u8]) = if stdout_first {
            (
                Box::new(child.stdout.take().expect("stdout")),
                stdout,
                stderr,
            )
        } else {
            (
                Box::new(child.stderr.take().expect("stderr")),
                stderr,
                stdout,
            )
        };
        let (sender, receiver) = mpsc::channel();
        let size = small.len();
        std::thread::spawn(move || {
            let mut observed = vec![0; size];
            let _ = sender.send(reader.read_exact(&mut observed).map(|_| observed));
        });
        let first = receiver.recv_timeout(Duration::from_secs(10));
        if !matches!(&first, Ok(Ok(_))) {
            let _ = child.kill();
            child.wait().expect("reap blocked rtk process");
        }
        let first = first
            .expect("small stream arrived while the other pipe was blocked")
            .expect("read small stream");
        let output = child.wait_with_output().expect("rtk output");
        assert_eq!(first, small);
        assert!(output.status.success());
        let remaining = if stdout_first {
            output.stderr
        } else {
            output.stdout
        };
        assert_eq!(remaining.len(), large.len());
        assert!(remaining == large);
    }

    #[test]
    fn arc_status_tee_always_saves_native_output() {
        let dir = tempdir().expect("temp dir");
        let entries = "     modified:    path/file.txt\n".repeat(40);
        let raw = format!(
            "On branch trunk\nChanges not staged for commit:\n{entries}no changes added to commit (use \"arc add\" and/or \"arc commit -a\")"
        );
        let output = run_rtk_fixture(
            dir.path(),
            &["arc", "status"],
            None,
            raw.as_bytes(),
            b"",
            0,
            true,
        );
        assert!(output.status.success());
        let shown = String::from_utf8(output.stdout).expect("compacted status");
        assert!(
            shown.contains(" M path/file.txt\n[full output: "),
            "{shown:?}"
        );
        assert!(shown.ends_with("]\n"), "{shown:?}");
        let logs: Vec<_> = fs::read_dir(dir.path().join("tee"))
            .expect("tee directory")
            .map(|entry| entry.expect("tee log").path())
            .collect();
        assert_eq!(logs.len(), 1);
        assert_eq!(
            fs::read(&logs[0]).expect("read tee capture"),
            raw.as_bytes()
        );
    }

    #[test]
    fn arc_status_explicit_output_modes_stay_native() {
        let raw = b"\0\xff\0";
        for flag in [
            "--short",
            "-s",
            "--json",
            "-z",
            "--porcelain",
            "--porcelain=v2",
            "-sz",
        ] {
            let output = run_rtk_bytes(&["arc", "status", flag], None, raw, b"");
            assert!(output.status.success(), "{flag}: {}", output.status);
            assert_eq!(output.stdout, raw, "{flag}");
        }
    }

    #[test]
    fn arc_status_stderr_preserves_both_native_streams() {
        let stdout = "On branch trunk\nUntracked files:\n    path/new.txt\n";
        for stderr in [
            "warning: fetch failed (use \"arc fetch\" to update refs)\n",
            "    looks-like-a-path.txt\n",
        ] {
            let output = run_rtk(&["arc", "status"], None, stdout, stderr);
            assert!(output.status.success());
            assert_eq!(output.stdout, stdout.as_bytes());
            assert_eq!(output.stderr, stderr.as_bytes());
        }
    }

    #[test]
    fn arc_status_stderr_cannot_extend_unterminated_filename() {
        let stdout = b"On branch trunk\nUntracked files:\n    existing.txt";
        let stderr = b"warning: metadata unavailable\n";
        let output = run_rtk_bytes(&["arc", "status"], None, stdout, stderr);
        assert!(output.status.success());
        assert_eq!(output.stdout, stdout);
        assert_eq!(output.stderr, stderr);
    }

    #[test]
    fn arc_status_stderr_fallback_saves_non_utf8_tee_capture() {
        let dir = tempdir().expect("temp dir");
        let paths = "    path/new.txt\n".repeat(40);
        let stdout = format!("On branch trunk\nUntracked files:\n{paths}    existing.txt");
        let stderr = b"warning: metadata unavailable \xff\r\nfinal diagnostic";
        let output = run_rtk_fixture(
            dir.path(),
            &["arc", "status"],
            None,
            stdout.as_bytes(),
            stderr,
            0,
            true,
        );
        assert!(output.status.success());
        assert_eq!(output.stdout, stdout.as_bytes());
        assert_eq!(output.stderr, stderr);
        let logs: Vec<_> = fs::read_dir(dir.path().join("tee"))
            .expect("tee directory")
            .map(|entry| entry.expect("tee log").path())
            .collect();
        assert_eq!(logs.len(), 1);
        let saved = fs::read(&logs[0]).expect("read tee capture");
        assert_eq!(saved, [stdout.as_bytes(), stderr].concat());
    }

    #[test]
    fn arc_status_stderr_tee_truncates_text_at_a_character_boundary() {
        const LIMIT: usize = 1024 * 1024;
        let mut text = vec![b'a'; LIMIT - 1];
        text.extend_from_slice("я".as_bytes());
        // Exercise the same limit when the capture has spilled to disk.
        text.resize(11 * LIMIT, b'b');
        let mut binary = text.clone();
        binary.push(0xff);
        let marker = b"\n\n--- truncated at 1048576 bytes ---";

        for (case, stdout, stderr, retained) in [
            (
                "stdout",
                &text[..LIMIT + 1],
                b"warning".as_slice(),
                LIMIT - 1,
            ),
            ("stderr", &text[..8], &text[8..], LIMIT - 1),
            ("binary", binary.as_slice(), b"warning".as_slice(), LIMIT),
            (
                "split across streams",
                &text[..LIMIT],
                &text[LIMIT..LIMIT + 1],
                LIMIT,
            ),
        ] {
            let dir = tempdir().expect("temp dir");
            let output = run_rtk_fixture(
                dir.path(),
                &["arc", "status"],
                None,
                stdout,
                stderr,
                0,
                true,
            );
            assert!(output.status.success(), "{case}");
            assert!(output.stdout == stdout && output.stderr == stderr, "{case}");
            let entry = fs::read_dir(dir.path().join("tee"))
                .expect("tee directory")
                .next()
                .expect("tee log")
                .expect("directory entry");
            let saved = fs::read(entry.path()).expect("read tee capture");
            let prefix = saved
                .strip_suffix(marker.as_slice())
                .expect("truncation marker");
            assert!(
                prefix == &text[..retained],
                "{case}: saved {} bytes",
                prefix.len()
            );
        }
    }

    #[test]
    fn arc_status_pipe_filter_preserves_native_clean_output() {
        let raw = "On branch trunk\nYour branch is up-to-date with 'arcadia/users/me/trunk'.\nnothing to commit, working directory clean\n";
        let output = run_rtk(&["pipe", "-f", "arc-status"], Some(raw), "", "");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), raw);
    }

    #[test]
    fn arc_status_pipe_preserves_qualified_section_headers() {
        let raw = "On branch topic\nUntracked files: some files hidden\n    other\n";
        let output = run_rtk(&["pipe", "-f", "arc-status"], Some(raw), "", "");
        assert!(output.status.success());
        assert_eq!(output.stdout, raw.as_bytes());
    }

    #[test]
    fn explicit_arc_status_inherits_output_even_when_tee_is_always_enabled() {
        let dir = tempdir().expect("temp dir");
        let raw = b"file\0".repeat(200);
        let output = run_rtk_fixture(
            dir.path(),
            &["arc", "status", "-z"],
            None,
            &raw,
            b"native diagnostic\n",
            0,
            true,
        );
        assert!(output.status.success());
        assert_eq!(output.stdout, raw);
        assert_eq!(output.stderr, b"native diagnostic\n");
        assert!(!dir.path().join("tee").exists());
    }
}
