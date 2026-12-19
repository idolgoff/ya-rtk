#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const MIXED: &str = include_str!("fixtures/ya_jsonl/mixed-test.jsonl");
const EXCEPTION: &str = include_str!("fixtures/ya_jsonl/exception-epilogue.jsonl");

fn base_command(dir: &Path) -> Command {
    base_command_with_tee_mode(dir, "failures")
}

fn base_command_with_tee_mode(dir: &Path, tee_mode: &str) -> Command {
    // dirs uses HOME on macOS and XDG_CONFIG_HOME on other Unix platforms.
    // Configure only the child process, so parallel tests and user settings
    // cannot change the tee policy exercised by this fixture.
    let test_home = dir.join("home");
    let config_root = if cfg!(target_os = "macos") {
        test_home.join("Library/Application Support")
    } else {
        test_home.join(".config")
    };
    let config_dir = config_root.join("rtk");
    fs::create_dir_all(&config_dir).expect("create isolated config directory");
    fs::write(
        config_dir.join("config.toml"),
        format!(
            "[tee]\nenabled = true\nmode = \"{tee_mode}\"\nmax_files = 20\nmax_file_size = 1048576\n"
        ),
    )
    .expect("write isolated tee config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_rtk"));
    command
        .current_dir(dir)
        .env("HOME", test_home)
        .env("XDG_CONFIG_HOME", config_root)
        .env("CLAUDE_CONFIG_DIR", dir.join("claude-config"))
        .env("RTK_DB_PATH", dir.join("history.db"))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("RTK_NO_TOML", "1")
        .env("RTK_TEE_DIR", dir.join("tee"));
    command
}

fn pipe(dir: &Path, filter: &str, input: &str) -> Output {
    pipe_with_tee(dir, filter, input, false)
}

fn pipe_with_tee(dir: &Path, filter: &str, input: &str, tee: bool) -> Output {
    let mut child = base_command(dir)
        .args(["pipe", "-f", filter])
        .env("RTK_TEE", if tee { "1" } else { "0" })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk pipe");
    child
        .stdin
        .take()
        .expect("pipe stdin")
        .write_all(input.as_bytes())
        .expect("write pipe input");
    child.wait_with_output().expect("wait for rtk pipe")
}

fn install_fake_ya(dir: &Path, fixture: &str) {
    let fixture_path = dir.join("producer.jsonl");
    fs::write(&fixture_path, fixture).expect("write producer fixture");
    let executable = dir.join("ya");
    fs::write(
        &executable,
        "#!/bin/sh\n\
         printf '%s\\n' 'native stderr preamble' >&2\n\
         cat \"$RTK_JSONL_TEST_FIXTURE\" >&2\n\
         printf '%s\\n' 'native stdout epilogue'\n\
         exit \"$RTK_JSONL_TEST_EXIT\"\n",
    )
    .expect("write fake ya");
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).expect("chmod fake ya");
}

fn live(dir: &Path, args: &[&str], fixture: &str, child_status: i32, tee: bool) -> Output {
    live_with_tee_mode(dir, args, fixture, child_status, tee, "failures")
}

fn live_with_tee_mode(
    dir: &Path,
    args: &[&str],
    fixture: &str,
    child_status: i32,
    tee: bool,
    tee_mode: &str,
) -> Output {
    install_fake_ya(dir, fixture);
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(dir.to_path_buf())
        .chain(std::env::split_paths(&inherited_path))
        .collect::<Vec<PathBuf>>();
    base_command_with_tee_mode(dir, tee_mode)
        .args(args)
        .env("PATH", std::env::join_paths(path).expect("PATH"))
        .env("RTK_JSONL_TEST_FIXTURE", dir.join("producer.jsonl"))
        .env("RTK_JSONL_TEST_EXIT", child_status.to_string())
        .env("RTK_TEE", if tee { "1" } else { "0" })
        .output()
        .expect("run rtk ya")
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn has_jsonl_summary(shown: &str) -> bool {
    shown.contains("ya test result") || shown.contains("ya make result")
}

fn assert_jsonl_summary(output: &Output, handler: &str, exit_code: i32) {
    let shown = combined(output);
    assert!(shown.contains(&format!("ya {handler} result")), "{shown}");
    assert!(
        shown.contains(&format!("\"exit_code\":{exit_code}")),
        "{shown}"
    );
    assert!(shown.contains("counters"), "{shown}");
    assert!(
        shown.contains("AssertionError: expected 7, got 5"),
        "{shown}"
    );
    assert!(shown.contains("Review the failing assertion"), "{shown}");
    assert!(shown.contains("Use the test filter"), "{shown}");
    assert!(
        !shown.contains("downloaded_bytes"),
        "progress noise leaked: {shown}"
    );
}

#[test]
fn pipe_aliases_render_complete_jsonl_and_keep_pipe_exit_independent() {
    let dir = tempfile::tempdir().expect("tempdir");
    for filter in ["ya", "ya-test", "ya-build"] {
        let result = pipe(dir.path(), filter, MIXED);
        assert!(
            result.status.success(),
            "filter {filter}: {:?}",
            result.status
        );
        assert_jsonl_summary(&result, "test", 10);
        let shown = combined(&result);
        assert!(shown.contains("native warning before start"), "{shown}");
        assert!(shown.contains("native output between events"), "{shown}");
        assert!(shown.contains("test stderr context"), "{shown}");
        assert!(shown.contains("slowest_tests"), "{shown}");
    }
}

#[test]
fn pipe_keeps_finished_status_authoritative_when_fail_records_are_present() {
    let dir = tempfile::tempdir().expect("tempdir");
    let raw = MIXED
        .replace("\"exit_code\":10", "\"exit_code\":0")
        .replace("\"category\":\"test_failed\"", "\"category\":\"success\"");
    let result = pipe(dir.path(), "ya-test", &raw);
    assert!(
        result.status.success(),
        "pipe status is independent: {:?}",
        result.status
    );
    let shown = combined(&result);
    assert!(shown.contains("\"exit_code\":0"), "{shown}");
    assert!(
        shown.contains("AssertionError: expected 7, got 5"),
        "failure remains diagnostic: {shown}"
    );
}

#[test]
fn pipe_rejects_untrusted_jsonl_and_returns_the_original_input() {
    let dir = tempfile::tempdir().expect("tempdir");
    let incomplete = MIXED
        .lines()
        .filter(|line| !line.contains("\"type\":\"finished\""))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let unknown = MIXED.replace("\"type\":\"message\"", "\"type\":\"future\"");
    let malformed = MIXED.replace(
        "native output between events\n",
        "native output between events\n{malformed event}\n",
    );
    let malformed_progress = MIXED.replace("\"active\":1", "\"active\":\"bad\"");

    for raw in [&incomplete, &unknown, &malformed, &malformed_progress] {
        let result = pipe(dir.path(), "ya", raw);
        assert!(
            result.status.success(),
            "pipe itself succeeds: {:?}",
            result.status
        );
        assert_eq!(
            result.stdout,
            raw.as_bytes(),
            "raw fallback must retain input"
        );
        let warning = String::from_utf8_lossy(&result.stderr);
        assert!(
            warning.contains("JSONL"),
            "expected explicit warning, got: {warning}"
        );
    }
}

#[cfg(unix)]
#[test]
fn live_test_and_build_routes_use_jsonl_summary_and_preserve_child_status() {
    let dir = tempfile::tempdir().expect("tempdir");
    let test = live(dir.path(), &["ya", "test", "fixture"], MIXED, 10, false);
    assert_eq!(test.status.code(), Some(10));
    assert_jsonl_summary(&test, "test", 10);
    let shown = combined(&test);
    assert!(shown.contains("native stderr preamble"), "{shown}");
    assert!(shown.contains("native stdout epilogue"), "{shown}");

    // A tiny exception plus native prefixes is cheaper verbatim: the usual
    // never-worse guard must retain it, including the child status.
    let tiny = live(dir.path(), &["ya", "make", "fixture"], EXCEPTION, 3, false);
    assert_eq!(tiny.status.code(), Some(3));
    let shown = combined(&tiny);
    assert!(!has_jsonl_summary(&shown), "{shown}");
    assert!(shown.contains(EXCEPTION), "{shown}");

    // The same exception after normal build progress exercises the compact
    // route without requiring RTK to expand the producer's short output.
    let progress =
        "{\"type\":\"progress\",\"stage\":\"build\",\"active\":1,\"done\":0,\"total\":1}\n"
            .repeat(8);
    let build_input = EXCEPTION.replacen('\n', &format!("\n{progress}"), 1);
    let build = live(
        dir.path(),
        &["ya", "make", "fixture"],
        &build_input,
        3,
        false,
    );
    assert_eq!(build.status.code(), Some(3));
    let shown = combined(&build);
    assert!(shown.contains("ya make result"), "{shown}");
    assert!(shown.contains("\"exit_code\":3"), "{shown}");
    assert!(shown.contains("Could not read custom context"), "{shown}");
    assert!(
        shown.contains("Traceback (most recent call last):"),
        "{shown}"
    );
    assert!(shown.contains("ValueError: invalid context"), "{shown}");
    assert!(shown.contains("native stderr preamble"), "{shown}");
    assert!(shown.contains("native stdout epilogue"), "{shown}");
}

#[cfg(unix)]
#[test]
fn live_exit_mismatch_falls_back_to_raw_without_changing_child_status() {
    let dir = tempfile::tempdir().expect("tempdir");
    let result = live(dir.path(), &["ya", "test", "fixture"], MIXED, 7, false);
    assert_eq!(result.status.code(), Some(7));
    let shown = combined(&result);
    assert!(
        !has_jsonl_summary(&shown),
        "unverified summary leaked: {shown}"
    );
    assert!(
        shown.contains("\"type\":\"started\""),
        "raw start event lost: {shown}"
    );
    assert!(
        shown.contains("\"type\":\"finished\""),
        "raw final event lost: {shown}"
    );
    let warning = String::from_utf8_lossy(&result.stderr);
    assert!(
        warning.contains("JSONL"),
        "expected explicit warning, got: {warning}"
    );
}

#[cfg(unix)]
#[test]
fn live_unknown_or_incomplete_jsonl_falls_back_without_legacy_compaction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let unknown = MIXED.replace("\"type\":\"message\"", "\"type\":\"future\"");
    let incomplete = MIXED
        .lines()
        .filter(|line| !line.contains("\"type\":\"finished\""))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    for raw in [&unknown, &incomplete] {
        let result = live(dir.path(), &["ya", "test", "fixture"], raw, 10, false);
        assert_eq!(result.status.code(), Some(10));
        let shown = combined(&result);
        assert!(
            !has_jsonl_summary(&shown),
            "unverified summary leaked: {shown}"
        );
        assert!(
            shown.contains("\"type\":\"started\""),
            "raw event lost: {shown}"
        );
        assert!(
            shown.contains("\"type\":\"fail\""),
            "failure diagnostic lost: {shown}"
        );
        assert!(String::from_utf8_lossy(&result.stderr).contains("JSONL"));
    }
}

#[cfg(unix)]
#[test]
fn live_late_json_object_after_emitted_text_does_not_add_a_second_summary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let late = format!(
        "[fail] legacy prefix\nE   AssertionError: old text mode\n------ FAIL: 1 - FAIL suite\n{MIXED}"
    );
    let result = live(dir.path(), &["ya", "test", "fixture"], &late, 10, false);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    assert!(
        !has_jsonl_summary(&shown),
        "late structured stream must not add summary: {shown}"
    );
    assert!(
        shown.contains("legacy prefix"),
        "previously emitted text must remain visible: {shown}"
    );
    assert!(
        shown.contains("\"type\":\"started\""),
        "late JSONL must fall back raw: {shown}"
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("follows displayed text"));
}

#[cfg(unix)]
#[test]
fn explicit_machine_and_legacy_output_modes_pass_through_unfiltered() {
    let dir = tempfile::tempdir().expect("tempdir");
    for args in [
        vec!["ya", "make", "-T", "fixture"],
        vec!["ya", "make", "-G", "fixture"],
        vec!["ya", "make", "--output-style=jsonl", "fixture"],
    ] {
        let result = live(dir.path(), &args, MIXED, 10, false);
        assert_eq!(result.status.code(), Some(10), "args={args:?}");
        let shown = combined(&result);
        assert!(
            !has_jsonl_summary(&shown),
            "output mode should stay raw: {shown}"
        );
        assert!(
            shown.contains("\"type\":\"started\""),
            "raw stream missing: {shown}"
        );
        assert!(
            shown.contains("native stderr preamble"),
            "raw preamble missing: {shown}"
        );
    }
}

#[cfg(unix)]
#[test]
fn clustered_listing_and_output_flags_preserve_native_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let listing = "example/pkg::test_one\nexample/pkg::test_two\n";
    for flag in ["-tL", "-ttL", "-tT", "-tG", "-AL"] {
        let result = live(
            dir.path(),
            &["ya", "make", flag, "fixture"],
            listing,
            0,
            true,
        );
        assert!(result.status.success(), "{flag}");
        assert_eq!(result.stdout, b"native stdout epilogue\n", "{flag}");
        assert_eq!(
            result.stderr,
            format!("native stderr preamble\n{listing}").as_bytes(),
            "{flag}"
        );
    }
}

#[cfg(unix)]
const START: &str = r#"{"type":"started","handler":"test"}"#;
const SUCCESS: &str = r#"{"type":"finished","exit_code":0,"category":null,"counters":{}}"#;

fn saved_diagnostics(shown: &str) -> String {
    let path = shown
        .lines()
        .find_map(|line| {
            let command = line.strip_prefix("Read saved diagnostics: ")?;
            let (_, argument) = command.split_once(" ya-log -- ")?;
            argument.strip_prefix('\'')?.strip_suffix('\'')
        })
        .expect("one quoted saved-reader path")
        .replace("'\\''", "'");
    fs::read_to_string(path).unwrap()
}

fn repeated_warnings() -> String {
    [
        START,
        r#"{"type":"message","ts":1,"severity":"warning","path":"example/first","details":{"nested":{"a":1,"b":2}},"text":"repeat this long warning across multiple targets"}"#,
        r#"{"type":"progress","stage":"test","done":1}"#,
        "native diagnostic",
        r#"{"type":"message","ts":2,"severity":"warning","path":"example/second","details":{"nested":{"b":2,"a":1}},"text":"repeat this long warning across multiple targets"}"#,
        r#"{"type":"message","ts":3,"severity":"warning","path":"example/first","details":{"nested":{"a":1,"b":2}},"text":"repeat this long warning across multiple targets"}"#,
        r#"{"type":"message","severity":"warning","details":{"nested":{"a":1,"b":3}},"text":"repeat this long warning across multiple targets"}"#,
        r#"{"type":"message","severity":"error","details":{"nested":{"a":1,"b":2}},"text":"repeat this long warning across multiple targets"}"#,
        r#"{"type":"message","severity":"warning","path":null,"details":{"nested":{"a":1,"b":2}},"text":"repeat this long warning across multiple targets"}"#,
        r#"{"type":"message","severity":"warning","details":{"nested":{"a":1,"b":2}},"text":"repeat this long warning across multiple targets"}"#,
        SUCCESS,
        "",
    ]
    .join("\n")
}

#[test]
fn groups_identical_warnings_on_pipe_and_live_without_a_tee() {
    let raw = repeated_warnings();
    let dir = tempfile::tempdir().unwrap();
    for (result, offset) in [
        (pipe(dir.path(), "ya-test", &raw), 0),
        (live(dir.path(), &["ya", "test"], &raw, 0, false), 2),
    ] {
        assert_eq!(result.status.code(), Some(0));
        let shown = combined(&result);
        assert!(shown.contains("message (5 occurrences)"), "{shown}");
        assert_eq!(shown.matches("repeat this long warning").count(), 3);
        for (line, path) in [
            (2, r#" "example/first""#),
            (5, r#" "example/second""#),
            (6, r#" "example/first""#),
            (9, " null"),
            (10, ""),
        ] {
            assert!(
                shown.contains(&format!("[raw line {}]{path}\n", line + offset)),
                "{shown}"
            );
        }
        assert!(shown.contains("native diagnostic"));
        assert!(shown.contains(r#"{"nested":{"a":1,"b":3}}"#));
        assert!(shown.contains(r#""severity":"error""#));
        assert!(!dir.path().join("tee").exists());
    }
}

#[test]
fn live_warning_group_with_complete_tee_links_to_the_saved_reader_once() {
    let dir = tempfile::tempdir().unwrap();
    let raw = repeated_warnings();
    let shown = combined(&live_with_tee_mode(
        dir.path(),
        &["ya", "test"],
        &raw,
        0,
        true,
        "always",
    ));
    assert!(shown.contains("5 occurrences"));
    let prefix = "Read saved diagnostics: ";
    assert_eq!(shown.matches(prefix).count(), 1);
    assert!(saved_diagnostics(&shown).ends_with(&raw));
    let command = shown
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .expect("saved reader command");
    let recovered = Command::new("/bin/sh")
        .args(["-c", command])
        .current_dir(dir.path())
        .env("PATH", dir.path())
        .output()
        .unwrap();
    assert!(recovered.status.success(), "{recovered:?}");
    let index = String::from_utf8(recovered.stdout).unwrap();
    assert!(index.contains("Ya log index"), "{index}");
    assert!(index.contains("repeat this long warning"), "{index}");
}

#[test]
fn warnings_remain_separate_on_failed_builds() {
    let raw = repeated_warnings();
    let dir = tempfile::tempdir().unwrap();
    for (exit, final_event) in [
        (
            2,
            r#"{"type":"finished","exit_code":2,"category":"build_failed","counters":{}}"#,
        ),
        (
            0,
            r#"{"type":"finished","exit_code":0,"category":"configure_error","counters":{}}"#,
        ),
        (
            0,
            r#"{"type":"finished","exit_code":0,"failed":{"build":["example/failure"]},"counters":{}}"#,
        ),
    ] {
        let fixture = raw.replace(SUCCESS, final_event);
        let shown = combined(&live(dir.path(), &["ya", "make"], &fixture, exit, false));
        assert!(!shown.contains("occurrences)"), "{shown}");
        assert_eq!(
            shown.matches("repeat this long warning").count(),
            7,
            "{shown}"
        );
    }
}

#[test]
fn large_warning_groups_preserve_exact_recovery_lines_or_fall_back_to_raw() {
    let dir = tempfile::tempdir().unwrap();
    for (bytes, fits_group) in [(16_000, true), (26_000, false)] {
        let warning = |path| {
            serde_json::json!({
                "type": "message",
                "severity": "warning",
                "path": path,
                "text": format!("start of warning {} end of warning", "x".repeat(bytes)),
            })
        };
        let raw = format!(
            "{START}\n{}\nindependent native line\n{}\n{SUCCESS}\n",
            warning("example/first"),
            warning("example/second")
        );
        let without_tee = pipe(dir.path(), "ya-test", &raw);
        if fits_group {
            let shown = combined(&without_tee);
            assert!(shown.contains("2 occurrences"));
            assert!(shown.contains("[raw line 2] \"example/first\""));
            assert!(shown.contains("[raw line 4] \"example/second\""));
            assert_eq!(shown.matches("start of warning").count(), 1);
        } else {
            assert_eq!(without_tee.stdout, raw.as_bytes());
            let shown = combined(&pipe_with_tee(dir.path(), "ya-test", &raw, true));
            assert!(!shown.contains("occurrences)"));
            assert!(shown.contains("[excerpt; see raw line 2]"));
            assert!(shown.contains("[excerpt; see raw line 4]"));
            let path = shown
                .lines()
                .find_map(|line| line.strip_prefix("Raw output: "))
                .unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), raw);
        }
    }
}

#[test]
fn large_target_inventory_is_neither_collapsed_nor_partially_grouped() {
    let dir = tempfile::tempdir().unwrap();
    let warnings: String = (0..110)
        .map(|index| {
            let warning = serde_json::json!({
                "type": "message",
                "severity": "warning",
                "path": format!("example/{index}/{}", "x".repeat(240)),
                "text": "a repeated warning",
            });
            format!("{warning}\n")
        })
        .collect();
    let raw = format!("{START}\n{warnings}{SUCCESS}\n");
    let result = pipe(dir.path(), "ya-test", &raw);
    assert_eq!(result.stdout, raw.as_bytes());
    let shown = combined(&pipe_with_tee(dir.path(), "ya-test", &raw, true));
    assert!(!shown.contains("occurrences)"));
    assert!(shown.contains("Showing 3 diagnostics; 107 omitted"));
    assert!(shown.contains("Final event and guidance: raw line 112"));
    assert_eq!(saved_diagnostics(&shown), raw);
}

#[test]
fn large_failure_inventory_samples_failures_before_the_large_finished_event() {
    let messages: String = (0..100)
        .map(|index| {
            let message = serde_json::json!({
                "type": "message",
                "severity": "info",
                "text": format!("info {index}: {}", "λ".repeat(200)),
            });
            format!("{message}\n")
        })
        .collect();
    let failures: String = (0..5)
        .map(|index| {
            let failure = serde_json::json!({
                "type": "fail",
                "path": format!("example/test-{index}"),
                "text": format!("actionable {index}: {} tail {index}", "λ".repeat(400)),
            });
            format!("{failure}\n")
        })
        .collect();
    let end = serde_json::json!({
        "type": "finished",
        "exit_code": 10,
        "category": "test_failed",
        "counters": {"tests": {"fail": 5}},
        "text": "x".repeat(9_000),
        "advice": "complete producer advice",
    });
    let raw = format!("{START}\n{messages}{failures}{end}\n");
    let dir = tempfile::tempdir().unwrap();
    let result = live(dir.path(), &["ya", "test"], &raw, 10, true);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    assert!(shown.starts_with("ya result {\"exit_code\":10,\"category\":\"test_failed\"}"));
    assert!(shown.contains("Showing 3 diagnostics; 103 omitted"));
    assert!(shown.contains("Final event and guidance: raw line 109"));
    assert!(shown.contains("actionable 0:"));
    assert!(shown.contains("actionable 1:"));
    assert!(shown.contains("actionable 2:"));
    assert!(!shown.contains("actionable 3:"));
    assert!(!shown.contains("info 0:"));
    let samples: Vec<_> = shown.split("fail [raw line ").skip(1).collect();
    assert_eq!(samples.len(), 3);
    assert!(samples
        .iter()
        .all(|sample| sample.len() + "fail [raw line ".len() <= 512));
    let saved = saved_diagnostics(&shown);
    assert!(saved.contains("actionable 4:"));
    assert_eq!(saved.lines().nth(108), raw.lines().last());
}

#[test]
fn large_failure_inventory_shows_a_late_error_without_fail_records() {
    let messages: String = (0..100)
        .map(|index| {
            let message = serde_json::json!({
                "type": "message",
                "severity": "info",
                "text": format!("info {index}: {}", "λ".repeat(200)),
            });
            format!("{message}\n")
        })
        .collect();
    let error = r#"{"type":"message","severity":"error","text":"sole actionable error"}"#;
    let finished = r#"{"type":"finished","exit_code":2,"category":"build_failed","counters":{}}"#;
    let raw = format!("{START}\n{messages}{error}\n{finished}\n");
    let dir = tempfile::tempdir().unwrap();
    let result = live(dir.path(), &["ya", "make"], &raw, 2, true);
    assert_eq!(result.status.code(), Some(2));
    let shown = combined(&result);
    let error_position = shown
        .find("message [raw line 104] {\"severity\":\"error\"}\nsole actionable error")
        .expect("error sample with its original source");
    let native_position = shown
        .find("native output [raw lines 1–2]")
        .expect("first lower-priority sample");
    let info_position = shown.find("info 0:").expect("second lower-priority sample");
    assert!(error_position < native_position && native_position < info_position);
    assert!(!shown.contains("info 1:"));
    assert!(shown.contains("Showing 3 diagnostics; 99 omitted"));
    assert!(shown.contains("Final event and guidance: raw line 105"));
    assert!(saved_diagnostics(&shown).ends_with(&raw));
}

fn test_stderr_fixture(stderr: &str) -> String {
    let stderr = serde_json::json!({
        "type": "message",
        "severity": "info",
        "path": "example/test",
        "details": { "tool": "test-runner" },
        "text": format!("Test command err:\r\n{stderr}"),
    });
    format!("{START}\n{stderr}\n{SUCCESS}\n")
}

#[test]
fn previews_successful_test_stderr_only_with_normal_complete_live_capture() {
    let payload = format!(
        "first stderr line\r\n{}\nthird stderr line",
        "🦀".repeat(300)
    );
    let raw = test_stderr_fixture(&payload);
    for (mode, enabled, usable, expected_preview) in [
        ("always", true, true, true),
        ("always", true, false, false),
        ("always", false, true, false),
        ("failures", true, true, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        if !usable {
            fs::write(dir.path().join("tee"), "block tee directory").unwrap();
        }
        let result = live_with_tee_mode(dir.path(), &["ya", "test"], &raw, 0, enabled, mode);
        assert_eq!(result.status.code(), Some(0));
        let shown = combined(&result);
        assert!(shown.contains(r#""path":"example/test","details":{"tool":"test-runner"}"#));
        if expected_preview {
            assert!(shown.contains("message [raw line 4]"));
            assert!(shown.contains("[test stderr excerpt]"));
            assert!(!shown.contains("third stderr line"), "{shown}");
            let first = "first stderr line\n";
            let (_, rest) = shown.split_once(first).unwrap();
            let second = rest.lines().next().unwrap();
            assert!(second.starts_with('🦀') && second.chars().all(|c| c == '🦀'));
            assert!(first.len() + second.len() <= 512);
            let saved = saved_diagnostics(&shown);
            assert_eq!(saved.lines().nth(3), raw.lines().nth(1));
            assert!(saved.contains("third stderr line"));
        } else {
            assert!(shown.contains(&payload));
            assert!(!shown.contains("test stderr excerpt"));
            assert!(!shown.contains("Read saved diagnostics: "));
            assert!(!dir.path().join("tee").is_dir());
        }
    }
}

#[test]
fn repeated_stderr_previews_keep_one_address_per_event_and_one_working_reader() {
    let dir = tempfile::tempdir().unwrap();
    let stderr = |id| {
        serde_json::json!({
            "type": "message", "severity": "info",
            "text": format!("Test command err:\nfirst {id}\nsecond\nhidden {id} {}", "x".repeat(1100))
        })
    };
    let warning = r#"{"type":"message","severity":"warning","text":"keep this warning"}"#;
    let raw = format!(
        "{START}\n{}\n{warning}\n{}\n{SUCCESS}\n",
        stderr(1),
        stderr(2)
    );
    let shown = combined(&live_with_tee_mode(
        dir.path(),
        &["ya", "test"],
        &raw,
        0,
        true,
        "always",
    ));
    assert!(shown.contains("keep this warning"));
    assert!(!shown.contains("hidden"));
    assert_eq!(shown.matches("[test stderr excerpt]").count(), 2);
    assert_eq!(shown.matches("Read saved diagnostics: ").count(), 1);
    assert!(shown.contains("Put --line N before --"));
    assert!(saved_diagnostics(&shown).ends_with(&raw));
    let reader = shown
        .lines()
        .find_map(|line| line.strip_prefix("Read saved diagnostics: "))
        .unwrap();
    for (id, line) in [(1, 4), (2, 6)] {
        assert_eq!(shown.matches(&format!("raw line {line}")).count(), 1);
        assert!(shown.contains(&format!("message [raw line {line}]")));
        assert!(shown.contains(&format!("first {id}\nsecond\n[test stderr excerpt]")));
        let command = reader.replacen(" ya-log -- ", &format!(" ya-log --line {line} -- "), 1);
        let result = Command::new("/bin/sh")
            .args(["-c", &command])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(combined(&result).contains(&format!("hidden {id}")));
    }
}

#[test]
fn keeps_test_stderr_with_a_partial_tee_or_failed_final_status() {
    let payload = format!(
        "first stderr line\n{}\nlast stderr line",
        "noise ".repeat(300)
    );
    let stderr = test_stderr_fixture(&payload);
    let raw = stderr.replacen(
        '\n',
        &format!(
            "\n{}",
            "{\"type\":\"progress\",\"stage\":\"test\",\"done\":1}\n".repeat(25_000)
        ),
        1,
    );
    let dir = tempfile::tempdir().unwrap();
    let shown = combined(&live_with_tee_mode(
        dir.path(),
        &["ya", "test"],
        &raw,
        0,
        true,
        "always",
    ));
    assert!(shown.contains(&payload));
    assert!(shown.contains("[partial output:"), "{shown}");
    assert!(!shown.contains("test stderr excerpt"));

    let failed = stderr.replace(
        SUCCESS,
        r#"{"type":"finished","exit_code":10,"counters":{}}"#,
    );
    let shown = combined(&live(dir.path(), &["ya", "test"], &failed, 10, true));
    assert!(shown.contains(&payload));
    assert!(!shown.contains("test stderr excerpt"));
}

#[test]
fn pipe_previews_test_stderr_only_when_recovery_is_already_needed() {
    let dir = tempfile::tempdir().unwrap();
    let raw = test_stderr_fixture(&format!("first\n{}\nlast", "x".repeat(1100)));
    let shown = combined(&pipe_with_tee(dir.path(), "ya-test", &raw, true));
    assert!(shown.contains(&"x".repeat(1100)));
    assert!(!dir.path().join("tee").exists());

    let raw = test_stderr_fixture(&format!("first\n{}\nlast", "x".repeat(25_000)));
    let shown = combined(&pipe_with_tee(dir.path(), "ya-test", &raw, true));
    assert!(shown.contains("message [raw line 2]"));
    assert!(shown.contains("[test stderr excerpt]"));
    assert!(!shown.contains(&"x".repeat(513)));
    assert_eq!(saved_diagnostics(&shown), raw);
}

#[test]
fn live_compact_jsonl_keeps_normal_failure_recovery() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Repeated progress leaves room for the optional recovery hint even when
    // the platform's temporary path is long. No diagnostic needs clipping.
    let progress =
        "{\"type\":\"progress\",\"stage\":\"build\",\"active\":1,\"done\":0,\"total\":1}\n"
            .repeat(8);
    let input = MIXED.replace(
        "{\"type\":\"finished\"",
        &format!("{progress}{{\"type\":\"finished\""),
    );
    let result = live(dir.path(), &["ya", "test", "fixture"], &input, 10, true);
    assert_eq!(result.status.code(), Some(10));
    assert_jsonl_summary(&result, "test", 10);
    let shown = combined(&result);
    assert!(shown.contains("[saved output:"), "{shown}");
    assert!(!shown.contains("excerpt;"), "{shown}");
    let files: Vec<_> = fs::read_dir(dir.path().join("tee"))
        .expect("tee directory")
        .map(|entry| entry.expect("tee entry").path())
        .collect();
    assert_eq!(files.len(), 1, "single published capture, no pending file");
    assert_eq!(
        files[0].extension().and_then(|ext| ext.to_str()),
        Some("log")
    );
    assert!(shown.contains(files[0].to_str().expect("path")), "{shown}");
    let saved = fs::read_to_string(&files[0]).expect("saved capture");
    assert_eq!(
        saved,
        format!("native stdout epilogue\nnative stderr preamble\n{input}")
    );
}

#[cfg(unix)]
#[test]
fn live_clips_large_diagnostics_only_with_a_complete_saved_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let large = format!(
        "{{\"type\":\"started\",\"handler\":\"test\"}}\n{{\"type\":\"fail\",\"name\":\"large_case\",\"text\":\"{}\"}}\n{{\"type\":\"finished\",\"exit_code\":10,\"category\":\"test_failed\",\"counters\":{{\"tests\":{{\"fail\":1}}}}}}\n",
        "x".repeat(32 * 1024)
    );
    let result = live(dir.path(), &["ya", "test", "fixture"], &large, 10, true);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    assert!(
        shown.len() <= 24 * 1024,
        "not bounded: {} bytes",
        shown.len()
    );
    assert!(
        shown.contains("Raw output:"),
        "recovery path required: {shown}"
    );
    assert!(
        shown.contains("excerpt; see raw line"),
        "physical source location required: {shown}"
    );
    let files: Vec<_> = fs::read_dir(dir.path().join("tee"))
        .expect("tee directory")
        .map(|entry| entry.expect("tee entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .collect();
    assert_eq!(files.len(), 1);
    let saved = fs::read_to_string(&files[0]).expect("saved raw JSONL");
    assert!(
        saved.contains(&"x".repeat(32 * 1024)),
        "capture must be complete"
    );
}

#[cfg(unix)]
#[test]
fn live_does_not_clip_diagnostics_when_recovery_is_disabled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let large = format!(
        "{{\"type\":\"started\",\"handler\":\"test\"}}\n{{\"type\":\"fail\",\"name\":\"large_case\",\"text\":\"{}\"}}\n{{\"type\":\"finished\",\"exit_code\":10,\"counters\":{{}}}}\n",
        "x".repeat(32 * 1024)
    );
    let result = live(dir.path(), &["ya", "test", "fixture"], &large, 10, false);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    assert!(
        !has_jsonl_summary(&shown),
        "must not clip without recovery: {shown}"
    );
    assert!(
        shown.contains(&"x".repeat(32 * 1024)),
        "diagnostic must stay available"
    );
}

#[cfg(unix)]
#[test]
fn live_does_not_clip_diagnostics_when_saved_capture_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("tee"), "block tee directory creation").expect("block tee dir");
    let large = format!(
        "{{\"type\":\"started\",\"handler\":\"test\"}}\n{{\"type\":\"fail\",\"name\":\"large_case\",\"text\":\"{}\"}}\n{{\"type\":\"finished\",\"exit_code\":10,\"counters\":{{}}}}\n",
        "x".repeat(32 * 1024)
    );
    let result = live(dir.path(), &["ya", "test", "fixture"], &large, 10, true);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    assert!(
        !has_jsonl_summary(&shown),
        "must not clip without saved recovery: {shown}"
    );
    assert!(
        shown.contains(&"x".repeat(32 * 1024)),
        "diagnostic must stay available"
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("retaining raw output"));
}

fn progress_beyond_capture() -> String {
    let progress = format!(
        "{{\"type\":\"progress\",\"node\":{{\"path\":\"{}\",\"elapsed\":1}}}}\n",
        "p".repeat(4096)
    );
    progress.repeat(10_485_760 / progress.len() + 1)
}

fn late_diagnostics(progress: &str, exit_code: i32) -> String {
    format!(
        "{{\"type\":\"started\",\"handler\":\"test\"}}\n\
         {{\"type\":\"message\",\"severity\":\"info\",\"text\":\"early diagnostic\"}}\n\
         {progress}\
         {{\"type\":\"fail\",\"text\":\"late failure marker\"}}\n\
         {{\"type\":\"finished\",\"exit_code\":{exit_code},\"counters\":{{\"late_count\":17}}}}\n"
    )
}

#[test]
fn live_diagnostics_and_final_survive_progress_beyond_raw_capture() {
    let raw = late_diagnostics(&progress_beyond_capture(), 10);
    for mode in ["on", "off", "unwritable"] {
        let dir = tempfile::tempdir().expect("tempdir");
        if mode == "unwritable" {
            fs::write(dir.path().join("tee"), "not a directory").unwrap();
        }
        let result = live(dir.path(), &["ya", "test"], &raw, 10, mode != "off");
        assert_eq!(result.status.code(), Some(10), "mode={mode}");
        let shown = combined(&result);
        assert!(has_jsonl_summary(&shown), "mode={mode}");
        assert!(
            shown.len() < 24 * 1024,
            "progress should stay sparse: {mode}"
        );
        for marker in [
            "early diagnostic",
            "late failure marker",
            "late_count",
            "native stdout epilogue",
        ] {
            assert_eq!(shown.matches(marker).count(), 1, "{mode}: {marker}");
        }
        assert!(shown.contains("event line"));
        assert!(!shown.contains("[raw line"));
        assert!(!shown.contains("[excerpt"));
        assert_eq!(shown.contains("[partial output:"), mode == "on");
        if mode == "on" {
            let logs: Vec<_> = fs::read_dir(dir.path().join("tee")).unwrap().collect();
            assert_eq!(logs.len(), 1);
            let saved = fs::read_to_string(logs[0].as_ref().unwrap().path()).unwrap();
            assert!(
                !saved.contains("late failure marker"),
                "the hint must not promise complete recovery"
            );
        }
    }
}

#[test]
fn live_success_stays_sparse_after_raw_capture_limit() {
    let raw = late_diagnostics(&progress_beyond_capture(), 0);
    for tee_mode in ["failures", "always"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let result = live_with_tee_mode(dir.path(), &["ya", "test"], &raw, 0, true, tee_mode);
        assert_eq!(result.status.code(), Some(0), "mode={tee_mode}");
        let shown = combined(&result);
        assert!(has_jsonl_summary(&shown), "mode={tee_mode}");
        assert!(shown.len() < 24 * 1024, "mode={tee_mode}");
        assert!(shown.contains("\"exit_code\":0"), "mode={tee_mode}");
        assert_eq!(
            shown.contains("[partial output:"),
            tee_mode == "always",
            "successful commands retain recovery only in always mode"
        );
        let logs: Vec<_> = dir
            .path()
            .join("tee")
            .read_dir()
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(logs.len(), usize::from(tee_mode == "always"));
    }
}

#[test]
fn live_warning_groups_after_raw_capture_limit_reference_observation_order() {
    let raw = repeated_warnings().replacen('\n', &format!("\n{}", progress_beyond_capture()), 1);
    let dir = tempfile::tempdir().unwrap();
    let result = live_with_tee_mode(dir.path(), &["ya", "test"], &raw, 0, true, "always");
    assert_eq!(result.status.code(), Some(0));
    let shown = combined(&result);
    assert!(shown.contains("message (5 occurrences)"), "{shown}");
    for target in ["example/first", "example/second"] {
        assert!(shown
            .lines()
            .any(|line| line.starts_with("[event line ")
                && line.ends_with(&format!(" \"{target}\""))));
    }
    assert_eq!(shown.matches(r#"] "example/first""#).count(), 2);
    assert!(!shown.contains("[raw line"));
    assert!(shown.contains("[partial output:"));
}

#[test]
fn live_rejected_projection_keeps_late_records_without_claiming_a_summary() {
    let raw = late_diagnostics(&progress_beyond_capture(), 10);
    let unknown = raw.replace("\"type\":\"fail\"", "\"type\":\"future\"");
    let malformed = raw.replace(
        "{\"type\":\"fail\"", "{\"type\":\"progress\",\"node\":{\"error\":\"late malformed marker\"}}\n{\"type\":\"fail\""
    );
    for (input, status) in [(&unknown, 10), (&malformed, 10), (&raw, 7)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let result = live(dir.path(), &["ya", "test"], input, status, false);
        assert_eq!(result.status.code(), Some(status));
        let shown = combined(&result);
        assert!(!has_jsonl_summary(&shown));
        assert!(shown.contains("late failure marker"));
        assert!(shown.contains("\"type\":\"finished\""));
        assert!(shown.contains("early diagnostic"));
        assert!(shown.contains("not summarized"));
        if input == &malformed {
            assert!(shown.contains("late malformed marker"));
        }
    }
}

#[test]
fn live_oversized_diagnostic_streams_once_and_counts_the_entire_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    let large = "x".repeat(10_485_760 + 1);
    let raw = format!(
        "{{\"type\":\"started\",\"handler\":\"test\"}}\n\
         {{\"type\":\"message\",\"text\":\"first diagnostic {large}\"}}\n\
         {{\"type\":\"fail\",\"text\":\"last diagnostic\"}}\n\
         {{\"type\":\"finished\",\"exit_code\":10,\"counters\":{{}}}}\n"
    );
    let result = live(dir.path(), &["ya", "test"], &raw, 10, false);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    for marker in [
        "first diagnostic",
        "last diagnostic",
        "\"type\":\"finished\"",
        "\"type\":\"started\"",
    ] {
        assert_eq!(shown.matches(marker).count(), 1, "{marker}");
    }
    assert!(!has_jsonl_summary(&shown));
    assert!(!shown.contains("[excerpt"));
    let db = rusqlite::Connection::open(dir.path().join("history.db")).unwrap();
    let (input_tokens, output_tokens): (usize, usize) = db
        .query_row(
            "SELECT input_tokens, output_tokens FROM commands ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let normalized_bytes =
        raw.len() + "native stderr preamble\n".len() + "native stdout epilogue\n".len();
    assert_eq!(input_tokens, normalized_bytes.div_ceil(4));
    assert_eq!(
        output_tokens, input_tokens,
        "emitted output must not be measured from its capped prefix"
    );
}

#[test]
fn late_jsonl_after_large_legacy_prefix_has_one_recovery_owner() {
    let prefix = format!("{}\n", "legacy progress ".repeat(256));
    let raw = format!(
        "{}{}",
        prefix.repeat(10_485_760 / prefix.len() + 1),
        EXCEPTION
    );
    for subcommand in ["make", "test"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let result = live(dir.path(), &["ya", subcommand], &raw, 3, true);
        assert_eq!(result.status.code(), Some(3));
        let shown = combined(&result);
        assert!(shown.contains("Could not read custom context"));
        assert!(shown.contains("\"type\":\"finished\""));
        assert_eq!(
            shown.matches("[partial output:").count(),
            1,
            "one adapter hint"
        );
        assert!(!shown.contains("[full output:"));
        assert_eq!(
            fs::read_dir(dir.path().join("tee")).unwrap().count(),
            1,
            "one capture, no runner duplicate"
        );
    }
}

#[test]
fn streamed_projection_does_not_publish_a_hint_that_expands_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir(dir.path().join("tee")).unwrap();
    let retained = dir.path().join("tee/important.log");
    fs::write(&retained, "previously advertised diagnostics").unwrap();
    // Record metadata reaches the buffer limit even though the raw transcript
    // still fits. Every byte is displayed, leaving no room for an optional hint.
    let raw = format!(
        "{{\"type\":\"started\",\"handler\":\"test\"}}\n{}\
         {{\"type\":\"finished\",\"exit_code\":10,\"counters\":{{}}}}\n",
        "x\n".repeat(330_000)
    );
    let result = live(dir.path(), &["ya", "test"], &raw, 10, true);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    assert!(shown.contains("diagnostic buffer exceeded"));
    assert!(!shown.contains("[saved output:"));
    assert!(!shown.contains("[partial output:"));
    assert!(retained.exists());
    assert_eq!(
        fs::read_dir(dir.path().join("tee")).unwrap().count(),
        1,
        "unadvertised pending capture must be removed without rotation"
    );
}

#[test]
fn long_guidance_links_to_the_saved_final_record_only_with_inline_failure() {
    let dir = tempfile::tempdir().unwrap();
    let fail = r#"{"type":"fail","stage":"test","text":"expected two items"}"#;
    let finish = serde_json::json!({
        "type":"finished", "exit_code":10, "counters":{},
        "tips":["retry the test"], "advice":"optional guidance ".repeat(80)
    });
    let raw = format!("{START}\n{fail}\n{finish}\n");
    let result = live(dir.path(), &["ya", "test"], &raw, 10, true);
    assert_eq!(result.status.code(), Some(10));
    let shown = combined(&result);
    assert!(shown.contains("expected two items"));
    assert!(!shown.contains("optional guidance"));
    let hint = shown
        .lines()
        .find_map(|line| line.strip_prefix("Read full ya guidance: "))
        .unwrap();
    assert!(hint.contains(" ya-log --line 5 -- "), "{hint}");
    let recovered = Command::new("sh").args(["-c", hint]).output().unwrap();
    assert!(recovered.status.success());
    let detail = combined(&recovered);
    assert!(detail.contains("retry the test"));
    assert!(detail.contains(&"optional guidance ".repeat(80)));

    for (fixture, tee) in [
        (raw.clone(), false),
        (raw.replace(fail, ""), true),
        (
            raw.replace(
                fail,
                &format!(
                    "{}{}",
                    "{\"type\":\"progress\",\"stage\":\"test\",\"done\":1}\n".repeat(25_000),
                    fail
                ),
            ),
            true,
        ),
        (
            raw.replace(&"optional guidance ".repeat(80), "optional guidance"),
            true,
        ),
    ] {
        let shown = combined(&live(dir.path(), &["ya", "test"], &fixture, 10, tee));
        assert!(shown.contains("optional guidance"), "{shown}");
        assert!(!shown.contains("Read full ya guidance: "));
    }
}

#[test]
fn preserves_wide_integer_ids_in_summary_and_saved_detail() {
    let dir = tempfile::tempdir().unwrap();
    let progress = "{\"type\":\"progress\",\"stage\":\"test\",\"done\":1}\n".repeat(12);
    let sibling = r#"{"type":"message","text":"healthy sibling"}"#;
    for id in ["18446744073709551617", "-9223372036854775809"] {
        let record =
            format!(r#"{{"type":"fail","stage":"test","text":"lookup","details":{{"id":{id}}}}}"#);
        let raw = format!("{START}\n{progress}{sibling}\n{record}\n{SUCCESS}\n");
        let shown = combined(&pipe(dir.path(), "ya-test", &raw));
        assert!(shown.contains("ya test result"));
        assert!(shown.contains("healthy sibling"));
        assert!(shown.contains(&record));
        let path = dir.path().join("saved.log");
        fs::write(&path, &record).unwrap();
        let detail = base_command(dir.path())
            .args(["ya-log", "--line", "1"])
            .arg(path)
            .output()
            .unwrap();
        assert!(detail.status.success());
        assert!(combined(&detail).contains(&record));
    }
    let valid = r#"{"type":"message","text":"escaped \"18446744073709551617\"","details":[18446744073709551615,-9223372036854775808,123456789012345678901.5]}"#;
    let raw = format!("{START}\n{progress}{valid}\n{SUCCESS}\n");
    let shown = combined(&pipe(dir.path(), "ya-test", &raw));
    assert!(shown.contains("escaped \"18446744073709551617\""));
    assert!(shown.contains("18446744073709551615,-9223372036854775808"));
    let finish = r#"{"type":"finished","exit_code":0,"counters":{"n":18446744073709551617}}"#;
    let shown = combined(&pipe(
        dir.path(),
        "ya-test",
        &format!("{START}\n{progress}{finish}\n"),
    ));
    assert!(shown.contains(finish));
    assert!(shown.contains("not summarized"));
}

#[test]
fn keeps_native_ya_errors_when_no_summary_or_recovery_would_be_shown() {
    let dir = tempfile::tempdir().unwrap();
    let usage = "Do not know what to do with --example-option value\n";
    let startup = "Exception during module \"file_log\" initialization: permission denied\n";
    let traceback = format!("{startup}{}", "native frame\n".repeat(90));
    for (mode, filter) in [("test", "ya-test"), ("make", "ya-build")] {
        for (raw, expected) in [(usage, usage), (traceback.as_str(), startup)] {
            let shown = combined(&pipe(dir.path(), filter, raw));
            assert_eq!(shown, expected);
        }
        let noise = "native progress\n";
        assert!(combined(&pipe(dir.path(), filter, noise)).is_empty());
        install_fake_ya(dir.path(), "");
        fs::write(
            dir.path().join("ya"),
            "#!/bin/sh\ncat producer.jsonl >&2\nexit \"$RTK_JSONL_TEST_EXIT\"\n",
        )
        .unwrap();
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let paths =
            std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&inherited));
        let path = std::env::join_paths(paths).unwrap();
        let padded = format!("{:<488}\nframe\nframe\n", startup.trim_end());
        let boundary = "x".repeat(499);
        for (status, raw, expected) in [
            (4, usage, usage),
            (254, "Stop\n", "Stop\n"),
            (1, &traceback, &traceback),
            (0, noise, ""),
            (1, "", ""),
            (1, "Error: kept\n", "Error: kept\n"),
        ] {
            fs::write(dir.path().join("producer.jsonl"), raw).unwrap();
            let result = base_command(dir.path())
                .args(["ya", mode])
                .env("PATH", &path)
                .env("RTK_JSONL_TEST_EXIT", status.to_string())
                .env("RTK_TEE", "0")
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(status));
            assert_eq!(combined(&result), expected, "{mode} {status}");
        }
        for raw in [&padded, &boundary, &traceback] {
            fs::write(dir.path().join("producer.jsonl"), raw).unwrap();
            let result = base_command(dir.path())
                .args(["ya", mode])
                .env("PATH", &path)
                .env("RTK_JSONL_TEST_EXIT", "1")
                .env("RTK_TEE", "1")
                .output()
                .unwrap();
            let shown = combined(&result);
            assert_eq!(result.status.code(), Some(1));
            if raw == &traceback {
                assert!(shown.starts_with(startup) && shown.len() < raw.len());
                let saved = fs::read_dir(dir.path().join("tee"))
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|file| {
                        shown.contains(file.path().to_str().unwrap())
                            && fs::read_to_string(file.path()).unwrap() == *raw
                    });
                assert!(saved, "{shown}");
            } else {
                assert_eq!(shown.trim_end(), raw.trim_end());
            }
        }
    }
}
