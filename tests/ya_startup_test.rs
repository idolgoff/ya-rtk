#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const WARNING: &str = "Warn[example]: unrelated issue\n";
const ARGUMENT: &str = "Do not know what to do with --force-retest\n";
const STARTUP: &str = "Exception during module \"file_log\" initialization: private detail\n";
const UNKNOWN: &str = "ya: unknown option\n";
const FILE_LOG: &str = "ya: file_log initialization failed\n";

fn run(dir: &Path, mode: &str, raw: &str, status: i32, tee: bool) -> String {
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    let path = dir.join("input");
    fs::write(&path, raw).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_rtk"));
    if mode.starts_with("ya") {
        command
            .args(["pipe", "-f", mode])
            .stdin(Stdio::from(fs::File::open(path).unwrap()));
    } else {
        let fake = dir.join("ya");
        fs::write(
            &fake,
            "#!/bin/sh\n/bin/cat input >&2\nexit \"$TEST_STATUS\"\n",
        )
        .unwrap();
        fs::set_permissions(fake, fs::Permissions::from_mode(0o755)).unwrap();
        command
            .args(["ya", mode])
            .env("TEST_STATUS", status.to_string());
    }
    let output = command
        .current_dir(dir)
        .env("PATH", dir)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CLAUDE_CONFIG_DIR", dir.join("claude-config"))
        .env("RTK_DB_PATH", dir.join("history.db"))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("RTK_NO_TOML", "1")
        .env("RTK_TEE_DIR", dir.join("tee"))
        .env("RTK_TEE", if tee { "1" } else { "0" })
        .output()
        .unwrap();
    let shown = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    assert_eq!(output.status.code(), Some(status), "{mode}: {shown}");
    shown
}

#[test]
fn restores_missing_startup_diagnostics_alongside_warnings() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(ARGUMENT.len() + WARNING.len(), 74);
    for mode in ["make", "test", "ya", "ya-test", "ya-build"] {
        let status = if mode.starts_with("ya") { 0 } else { 4 };
        for (cause, reason) in [(ARGUMENT, UNKNOWN), (STARTUP, FILE_LOG)] {
            for raw in [format!("{cause}{WARNING}"), format!("{WARNING}{cause}")] {
                let shown = run(dir.path(), mode, &raw, status, true);
                assert_eq!(shown, format!("{WARNING}{reason}"), "{mode}");
            }
        }
        let raw = format!(
            "{WARNING}Do not know what to do with --token=secret value\n{STARTUP}{STARTUP}"
        );
        let shown = run(dir.path(), mode, &raw, status, false);
        assert_eq!(shown, format!("{WARNING}{UNKNOWN}{FILE_LOG}"), "{mode}");
    }
    assert!(!dir.path().join("tee").exists());
}

#[test]
fn recovery_obeys_the_capture_threshold_and_policy() {
    for mode in ["make", "test"] {
        for (size, tee) in [(499, true), (500, true), (501, true), (501, false)] {
            let dir = tempfile::tempdir().unwrap();
            let raw = format!(
                "{WARNING}{}\n{ARGUMENT}",
                "x".repeat(size - WARNING.len() - ARGUMENT.len() - 1)
            );
            let shown = run(dir.path(), mode, &raw, 4, tee);
            assert_eq!(shown.matches(WARNING).count(), 1);
            assert_eq!(shown.matches(UNKNOWN).count(), 1);
            assert!(!shown.contains("--force-retest"));
            if tee && size >= 500 {
                let files: Vec<_> = fs::read_dir(dir.path().join("tee"))
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                assert_eq!(files.len(), 1, "{shown}");
                assert!(shown.contains(files[0].to_str().unwrap()), "{shown}");
                assert_eq!(fs::read_to_string(&files[0]).unwrap(), raw);
            } else {
                assert_eq!(shown, format!("{WARNING}{UNKNOWN}"));
                assert!(!dir.path().join("tee").exists());
            }
        }
    }
}

#[test]
fn avoids_successes_quoted_examples_and_already_visible_reasons() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["make", "test"] {
        let raw = format!("{WARNING}{ARGUMENT}{STARTUP}");
        assert_eq!(run(dir.path(), mode, &raw, 0, false), WARNING);
    }
    for mode in ["make", "test", "ya", "ya-test", "ya-build"] {
        let status = if mode.starts_with("ya") { 0 } else { 4 };
        let raw = format!("{WARNING}> {ARGUMENT}\"{STARTUP}");
        assert_eq!(run(dir.path(), mode, &raw, status, false), WARNING);
        // [TM] is already preserved by the legacy filters
        let kept = "Exception during module \"file_log\" initialization: [TM] failure\n";
        let raw = format!("{WARNING}{kept}");
        assert_eq!(run(dir.path(), mode, &raw, status, false), raw);
    }
}

#[test]
fn pipe_budget_fallback_does_not_restore_argument_values() {
    let dir = tempfile::tempdir().unwrap();
    // a short progress marker expands into a longer suppression summary
    let raw = format!("{WARNING}Ok\nDo not know what to do with --token=secret");
    let shown = run(dir.path(), "ya-build", &raw, 0, false);
    assert!(shown.contains(WARNING) && shown.contains(UNKNOWN));
    assert!(!shown.contains("secret"));
    assert!(shown.len() <= raw.len());
}

#[test]
fn unavailable_capture_keeps_the_cause_without_a_log_hint() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("tee"), "not a directory").unwrap();
    let raw = format!("{STARTUP}{WARNING}{}", "private trace frame\n".repeat(2400));
    for mode in ["make", "test"] {
        let shown = run(dir.path(), mode, &raw, 1, true);
        assert_eq!(shown, format!("{WARNING}{FILE_LOG}"));
    }
}

#[test]
fn suppression_budget_uses_filtered_chunks_only() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = format!("{WARNING}Ok\nTOKEN=secret\n");
    let small = format!("{prefix}Do not know what to do with --x\n");
    let large = format!("{prefix}{ARGUMENT}");
    let control = format!("{prefix}Trace data omitted by the legacy filter\n");
    assert_eq!(small.len(), 79);
    let summary = "… 1× Ok progress suppressed\n";
    for (mode, status) in [("make", 4), ("ya-build", 0)] {
        for (input, expected) in [
            (&small, format!("{WARNING}{UNKNOWN}")),
            (&large, format!("{WARNING}{summary}{UNKNOWN}")),
            (&control, format!("{WARNING}{summary}")),
        ] {
            let shown = run(dir.path(), mode, input, status, false);
            assert_eq!(shown, expected, "{mode}");
            assert!(shown.len() <= input.len());
        }
    }
}

#[test]
fn recovery_does_not_expand_a_nearly_full_display() {
    let dir = tempfile::tempdir().unwrap();
    let warnings = format!(
        "Warn[example]: {}\nWarn[second0]: {}\n",
        "w".repeat(207),
        "w".repeat(208)
    );
    let raw = format!("{warnings}{ARGUMENT}{}\n", "x".repeat(9));
    assert_eq!(raw.len(), 500);
    for mode in ["make", "test"] {
        let shown = run(dir.path(), mode, &raw, 4, true);
        assert_eq!(shown, format!("{warnings}{UNKNOWN}"));
        assert!(shown.len() <= raw.len());
        assert_eq!(fs::read_dir(dir.path().join("tee")).unwrap().count(), 0);
    }
}

#[test]
fn test_output_cannot_steal_failure_coordinates() {
    for mode in ["test", "ya", "ya-test"] {
        let dir = tempfile::tempdir().unwrap();
        let data = format!(
            "[fail] testing testA\n{ARGUMENT}{}",
            "test output\n".repeat(99)
        );
        let out = run(
            dir.path(),
            mode,
            &data,
            if mode == "test" { 4 } else { 0 },
            true,
        );
        assert!(out.contains("[fail locations in saved output]"), "{out}");
        assert!(out.contains("1: [fail] testing testA"), "{out}");
        assert!(out.contains("[read first failure: sed"), "{out}");
        assert!(!out.contains(UNKNOWN), "{out}");
    }
}
