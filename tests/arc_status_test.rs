#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Output, Stdio};
    use tempfile::tempdir;

    fn arc_stub() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempdir().expect("temp dir");
        let bin = dir.path().join("bin");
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
        (dir, bin)
    }

    fn run_rtk(args: &[&str], stdin: Option<&str>, arc_stdout: &str, arc_stderr: &str) -> Output {
        let (dir, bin) = arc_stub();
        let stdout_file = dir.path().join("arc.stdout");
        let stderr_file = dir.path().join("arc.stderr");
        fs::write(&stdout_file, arc_stdout).expect("arc stdout");
        fs::write(&stderr_file, arc_stderr).expect("arc stderr");
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&inherited_path));
        let path = std::env::join_paths(paths).expect("PATH");

        let mut command = Command::new(env!("CARGO_BIN_EXE_rtk"));
        command
            .args(args)
            .env("PATH", path)
            .env("ARC_TEST_STDOUT_FILE", stdout_file)
            .env("ARC_TEST_STDERR_FILE", stderr_file)
            .env("HOME", dir.path())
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
                .write_all(input.as_bytes())
                .expect("write stdin");
        }
        child.wait_with_output().expect("rtk output")
    }

    #[test]
    fn arc_status_clean_keeps_native_tracking_output() {
        let raw = "On branch trunk\nYour branch is up-to-date with 'arcadia/users/me/trunk'.\nnothing to commit, working directory clean\n";
        let output = run_rtk(&["arc", "status"], None, raw, "");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), format!("{raw}\n"));
    }

    #[test]
    fn arc_status_explicit_output_modes_stay_native() {
        let raw =
            "On branch trunk\nChanges not staged for commit:\n        modified: path/file.txt\n";
        for flag in [
            "--short",
            "-s",
            "--json",
            "-z",
            "--porcelain",
            "--porcelain=v2",
        ] {
            let output = run_rtk(&["arc", "status", flag], None, raw, "");
            assert!(output.status.success(), "{flag}: {}", output.status);
            assert_eq!(String::from_utf8_lossy(&output.stdout), raw, "{flag}");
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
            format!("{stdout}{stderr}\n")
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
