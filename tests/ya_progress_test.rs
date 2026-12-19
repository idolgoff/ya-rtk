use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn read(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rtk"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .env("APPDATA", dir)
        .env("LOCALAPPDATA", dir)
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("PATH", dir)
        .arg("ya-log")
        .args(args)
        .args(["--", "saved log"])
        .output()
        .unwrap()
}

fn snapshot(dir: &Path, data: &str, brief: bool) -> String {
    let path = dir.join("saved log");
    fs::write(&path, data).unwrap();
    let result = read(
        dir,
        if brief {
            &["--progress", "--brief"]
        } else {
            &["--progress"]
        },
    );
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(path).unwrap(), data.as_bytes());
    assert!(result.stdout.len() < 8192);
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn separates_log_events_from_process_state() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("result.json"),
        r#"{"original_status":0,"state":"completed"}"#,
    )
    .unwrap();
    let data = concat!(
        r#"{"type":"progress","stage":"build","done":3,"total":3,"active":0}"#,
        "\r\n",
        r#"{"type":"finished","exit_code":12}"#
    );
    let result: Value = serde_json::from_str(&snapshot(dir, data, false)).unwrap();
    assert_eq!(result["state"], "progress");
    assert_eq!(result["done"], 3);
    assert_eq!(result["process"], "unknown");
    let short = snapshot(dir, data, true);
    assert!(short.starts_with("process=unknown last=build 3/3 active=0 log_age="));
    let finished: Value = serde_json::from_str(&snapshot(dir, &format!("{data}\n"), true)).unwrap();
    assert_eq!(finished["state"], "finished_event");
    assert_eq!(finished["process"], "unknown");
    assert_eq!(finished["exit_code"], 12);
    assert!(finished.get("original_status").is_none());
    for tail in [
        r#"{"type":"started"}"#,
        r#"{"type":"progress","stage":"build","done":-1,"total":4}"#,
    ] {
        let value: Value =
            serde_json::from_str(&snapshot(dir, &format!("{data}\n{tail}\n"), true)).unwrap();
        assert_eq!(value["state"], "no_recent_progress");
    }
}

#[test]
fn window_excludes_fragments_and_includes_exact_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let event = "{\"type\":\"progress\",\"stage\":\"configure\",\"done\":0,\"total\":2}\n";
    let tail = format!("{}{}", event, "x".repeat(256 * 1024 - event.len()));
    let complete = snapshot(temp.path(), &format!("header\n{tail}"), true);
    assert!(complete.contains("last=configure 0/2"));
    let fragment = snapshot(temp.path(), &format!("header {tail}"), true);
    assert!(fragment.contains("no_recent_progress"));
    assert!(snapshot(temp.path(), "", false).contains("no_recent_progress"));
}

#[test]
fn preserves_node_and_resource_details_or_marks_omissions() {
    let temp = tempfile::tempdir().unwrap();
    let mut data = json!({"type":"progress","stage":"build","done":1,"total":2,"active":1,
        "node":{"path":"pkg\n\u{9b}\u{2028}雪","elapsed":4}});
    let brief = snapshot(temp.path(), &format!("{data}\n"), true);
    assert!(brief.starts_with("process=unknown last=build"));
    assert!(!brief.contains(['\u{9b}', '\u{2028}']));
    assert_eq!(brief.lines().count(), 1);
    data["resources"] = json!([{"operation_id":123,"phase":"download"}]);
    let view: Value =
        serde_json::from_str(&snapshot(temp.path(), &format!("{data}\n"), true)).unwrap();
    assert_eq!(view["resources"], data["resources"]);
    assert_eq!(view["node"], data["node"]);
    let wide = format!("{data}\n").replace("123", "184467440737095516161");
    let view: Value = serde_json::from_str(&snapshot(temp.path(), &wide, true)).unwrap();
    assert_eq!(view["details_omitted"], true);
    assert!(view.get("resources").is_none());
    data["node"]["path"] = json!("x".repeat(20_000));
    let view: Value =
        serde_json::from_str(&snapshot(temp.path(), &format!("{data}\n"), false)).unwrap();
    assert_eq!(view["details_omitted"], true);
}

#[test]
fn rejects_incompatible_options_and_non_files() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("saved log"), "").unwrap();
    for args in [
        vec!["--brief"],
        vec!["--progress", "--search", "test"],
        vec!["--progress", "--where", "type=message"],
        vec!["--progress", "--line", "2"],
        vec!["--progress", "--matching-lines", "word"],
        vec!["--progress", "--page", "1"],
    ] {
        assert!(!read(temp.path(), &args).status.success(), "{args:?}");
    }
    fs::remove_file(temp.path().join("saved log")).unwrap();
    fs::create_dir(temp.path().join("saved log")).unwrap();
    assert!(!read(temp.path(), &["--progress"]).status.success());
}

#[test]
fn rejects_stale_history_and_never_rounds_identifiers_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = r#"{"type":"progress","stage":"build","done":2,"total":3"#;
    for value in ["9007199254740993.0", "1e-500"] {
        let event = format!("{prefix},\"resources\":[{{\"operation_id\":{value}}}]}}\n");
        let view: Value = serde_json::from_str(&snapshot(dir.path(), &event, true)).unwrap();
        assert_eq!(view["details_omitted"], true);
        assert!(view.get("resources").is_none());
    }
    let event = format!(
        "{prefix},\"node\":{{\"path\":\"{}\"}}}}\n",
        "\u{009b}".repeat(1995)
    );
    assert!(snapshot(dir.path(), &event, true).contains("details_omitted"));
    let event = format!("{prefix},\"node\":{{\"path\":\"x\u{202e}\",\"elapsed\":1.5}}}}\n");
    let node = snapshot(dir.path(), &event, true);
    assert!(!node.contains('\u{202e}'));
    assert!(node.contains("1.5"));
    let new_run = format!("{event}{{\"type\":\"started\",\"ts\":1e9999}}\n");
    assert!(snapshot(dir.path(), &new_run, true).contains("no_recent_progress"));
}
