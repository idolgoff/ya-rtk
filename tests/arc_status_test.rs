#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use tempfile::tempdir;

    fn arc_stub(dir: &Path) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir(&bin).expect("bin dir");
        let arc = bin.join("arc");
        fs::write(
            &arc,
            "#!/bin/sh\ncat \"$ARC_TEST_STDOUT_FILE\"\ncat \"$ARC_TEST_STDERR_FILE\" >&2\n",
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
        run_rtk_fixture(dir.path(), args, stdin, arc_stdout, arc_stderr, false)
    }

    fn run_rtk_fixture(
        dir: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
        arc_stdout: &[u8],
        arc_stderr: &[u8],
        tee_always: bool,
    ) -> Output {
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
        child.wait_with_output().expect("rtk output")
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
    fn arc_status_fallback_preserves_native_line_endings() {
        let raw =
            b"On branch trunk\r\nChanges not staged for commit:\r\n     modified:   path/file.txt";
        let output = run_rtk_bytes(&["arc", "status"], None, raw, b"");
        assert!(output.status.success());
        assert_eq!(output.stdout, raw);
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
    fn arc_status_unknown_stderr_appended_preserves_dirty_native_output() {
        let stdout = "On branch trunk\nUntracked files:\n    path/new.txt\n";
        let stderr = "warning: fetch failed (use \"arc fetch\" to update refs)\n";
        let output = run_rtk(&["arc", "status"], None, stdout, stderr);
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{stdout}{stderr}")
        );
    }

    #[test]
    fn arc_status_pipe_filter_preserves_native_clean_output() {
        let raw = "On branch trunk\nYour branch is up-to-date with 'arcadia/users/me/trunk'.\nnothing to commit, working directory clean\n";
        let output = run_rtk(&["pipe", "-f", "arc-status"], Some(raw), "", "");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), raw);
    }
}
