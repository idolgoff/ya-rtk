use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn isolated(command: &mut Command, dir: &Path) {
    command
        .current_dir(dir)
        .env("PATH", dir)
        .env("HOME", dir)
        .env("APPDATA", dir)
        .env("LOCALAPPDATA", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
        .env("RTK_TELEMETRY_DISABLED", "1");
}

fn rtk(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rtk"));
    isolated(&mut command, dir);
    command
}

fn reader(dir: &Path) -> Command {
    let mut command = rtk(dir);
    command.arg("ya-log");
    command
}

fn successful(output: Output) -> String {
    assert!(output.status.success(), "{:?}", output);
    assert!(
        output.stdout.len() <= 10 * 1024,
        "output exceeded page budget"
    );
    String::from_utf8(output.stdout)
        .expect("valid UTF-8 output")
        .replace("\r\n", "\n")
}

fn follow(dir: &Path, view: &str) -> String {
    let next = view
        .lines()
        .find_map(|line| line.strip_prefix("Next page: "))
        .expect("continuation command");
    let mut shell = if cfg!(windows) {
        let system_root = std::env::var_os("SystemRoot").expect("Windows system directory");
        let mut shell = Command::new(
            Path::new(&system_root).join("System32/WindowsPowerShell/v1.0/powershell.exe"),
        );
        shell.args(["-NoProfile", "-NonInteractive", "-Command"]);
        shell.arg(format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new(); {next}; exit $LASTEXITCODE"
        ));
        shell
    } else {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", next]);
        shell
    };
    isolated(&mut shell, dir);
    successful(shell.output().unwrap())
}

#[test]
fn indexes_mixed_fragments_and_resolves_physical_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stream.jsonl");
    let fixture = b"native warning\r\n\r\n{\"type\":\"started\"}\n\
        {\"type\":\"progress\"}\n\
        {\"type\":\"message\",\"severity\":\"info\",\"text\":\"Test command err:\\nline one\\nline two\"}\n\
        {\"type\":\"future_event\",\"data\":[1,2]}\n\
        {\"type\":\"fail\",\"path\":\"pkg/target\",\"text\":\"assertion failed\"}\n\
        {\"type\":\"finished\",\"exit_code\":10,\"advice\":\"retry\\nwith a filter\"}\n\
        {\"incomplete\"\n\xFFlast fragment";
    fs::write(&path, fixture).unwrap();

    let index = successful(reader(dir.path()).arg(&path).output().unwrap());
    assert!(index.find("line 7: fail").unwrap() < index.find("line 8: finished").unwrap());
    assert!(index.find("line 8: finished").unwrap() < index.find("line 5: message").unwrap());
    assert!(index.contains("line 1: native | native warning"));
    assert!(index.contains("line 6: unrecognized JSON future_event"));
    assert!(index.contains("line 9: malformed JSON"));
    assert!(index.contains("line 10: invalid UTF-8"));
    assert!(!index.contains("line 3:"));
    assert!(!index.contains("line 4:"));

    for (line, expected) in [
        ("2", "physical line 2 (blank)"),
        ("4", "physical line 4 (progress)"),
        ("5", "Test command err:\nline one\nline two"),
        ("6", "\"data\": [\n    1,\n    2\n  ]"),
        ("8", "retry\nwith a filter"),
        ("9", "{\"incomplete\""),
        ("10", "�last fragment"),
    ] {
        let detail = successful(
            reader(dir.path())
                .arg(&path)
                .args(["--line", line])
                .output()
                .unwrap(),
        );
        assert!(detail.contains(expected), "{detail}");
    }
    assert_eq!(fs::read(path).unwrap(), fixture);
}

#[test]
fn indexes_started_and_progress_with_unrecognized_fields_or_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routine.jsonl");
    let fixture = [
        r#"{"type":"started","ts":0,"epoch":1,"handler":"make"}"#,
        r#"{"type":"progress","ts":1,"stage":"build","node":{"path":null,"elapsed":0.1}}"#,
        r#"{"type":"progress","error":"critical"}"#,
        r#"{"type":"started","error":"setup did not run"}"#,
        r#"{"type":"started","handler":42}"#,
        r#"{"type":"progress","ts":"later","active":1}"#,
        r#"{"type":"progress","resources":[{"operation_id":1,"detail":"unexpected"}]}"#,
        r#"{"type":"progress","done":"two"}"#,
    ]
    .join("\n");
    fs::write(&path, fixture).unwrap();

    let index = successful(reader(dir.path()).arg(&path).output().unwrap());
    assert!(!index.contains("line 1:"));
    assert!(!index.contains("line 2:"));
    for (line, event, field) in [
        ("3", "progress", "\"error\": \"critical\""),
        ("4", "started", "\"error\": \"setup did not run\""),
        ("5", "started", "\"handler\": 42"),
        ("6", "progress", "\"ts\": \"later\""),
        ("7", "progress", "\"detail\": \"unexpected\""),
        ("8", "progress", "\"done\": \"two\""),
    ] {
        assert!(
            index.contains(&format!("line {line}: unrecognized JSON {event}")),
            "{index}"
        );
        let detail = successful(
            reader(dir.path())
                .arg(&path)
                .args(["--line", line])
                .output()
                .unwrap(),
        );
        assert!(
            detail.contains(&format!("physical line {line} (unrecognized JSON)")),
            "{detail}"
        );
        assert!(detail.contains(field), "{detail}");
    }
}

#[test]
fn follows_index_continuation_for_literal_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = Path::new("-- saved $name & 'notes’; 100%.jsonl");
    let executable_name = if cfg!(windows) {
        "rtk $name & 'binary’.exe"
    } else {
        "rtk $name & 'binary’"
    };
    let executable = dir.path().join(executable_name);
    let original = env!("CARGO_BIN_EXE_rtk");
    if fs::hard_link(original, &executable).is_err() {
        fs::copy(original, &executable).unwrap();
    }
    let mut fixture = String::new();
    for number in 1..=35 {
        fixture.push_str(&format!("native fragment {number}\n"));
    }
    fixture.push_str("{\"type\":\"fail\",\"text\":\"late failure\"}\n");
    fs::write(dir.path().join(path), fixture).unwrap();

    let invocation = if cfg!(unix) {
        Path::new(".").join(executable_name)
    } else {
        executable
    };
    let mut launch = Command::new(invocation);
    isolated(&mut launch, dir.path());
    let first = successful(launch.args(["ya-log", "--"]).arg(path).output().unwrap());
    assert!(first.contains("page 1/3"));
    assert!(first.contains("line 36: fail | late failure"));
    assert!(first.contains("line 15: native | native fragment 15"));
    assert!(!first.contains("line 16:"));

    let second = follow(dir.path(), &first);
    assert!(second.contains("page 2/3"));
    assert!(second.contains("line 16: native | native fragment 16"));
    assert!(!second.contains("line 36:"));

    let third = follow(dir.path(), &second);
    assert!(third.contains("page 3/3"));
    assert!(third.contains("line 35: native | native fragment 35"));
    assert!(!third.contains("Next page:"));
}

#[test]
fn puts_native_colored_failures_on_the_first_index_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.log");
    let fixture = format!(
        "{}  \x1b[31m[fail]\x1b[0m colored failure\n",
        "ordinary output\n".repeat(16)
    );
    fs::write(&path, fixture).unwrap();

    let first = successful(reader(dir.path()).arg(&path).output().unwrap());
    assert!(first.contains("page 1/2"));
    assert!(first.contains("line 17: native"), "{first}");
    assert!(first.contains("colored failure"), "{first}");
    assert!(!first.contains("line 16:"), "{first}");
    assert!(follow(dir.path(), &first).contains("line 16: native"));
}

#[test]
fn pages_a_single_multiline_record_in_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("saved log.jsonl");
    // Position a three-byte UTF-8 character across the first page boundary.
    let text = format!(
        "{}漢{}\ncharlie\nlast diagnostic line",
        "a".repeat(8186),
        "界".repeat(3200)
    );
    fs::write(
        &path,
        serde_json::json!({"type":"message", "text":text}).to_string(),
    )
    .unwrap();

    let first = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--line", "1"])
            .output()
            .unwrap(),
    );
    assert!(first.contains("page 1/3"));
    assert!(!first.contains('漢'));
    assert!(!first.contains("charlie"));

    let second = follow(dir.path(), &first);
    assert!(second.contains("page 2/3\n漢界"));
    assert!(!second.contains("charlie"));

    let third = follow(dir.path(), &second);
    assert!(third.contains("page 3/3"));
    assert!(third.contains("\ncharlie\nlast diagnostic line\n"));
    assert!(!third.contains("Next page:"));
}

#[test]
fn handles_unreadable_inputs_and_out_of_range_selections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.jsonl");
    fs::write(&path, b"").unwrap();
    let empty = successful(reader(dir.path()).arg(&path).output().unwrap());
    assert!(empty.contains("no diagnostic records"));

    let missing = dir.path().join("missing.jsonl");
    for (path, args, expected) in [
        (missing.as_path(), &[][..], "saved ya log"),
        (dir.path(), &[], "regular file"),
        (
            path.as_path(),
            &["--line", "1"][..],
            "physical line 1 is past",
        ),
        (path.as_path(), &["--page", "2"], "index page 2 is past"),
        (path.as_path(), &["--line", "0"], "invalid value"),
    ] {
        let output = reader(dir.path()).arg(path).args(args).output().unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn invalid_reader_option_reports_a_usage_error_with_leading_rtk_flags() {
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let paths = [OsStr::new("log.jsonl")].into_iter();
    #[cfg(unix)]
    let paths = paths.chain([OsStr::from_bytes(b"nonutf8-\xFF.jsonl")]);

    for path in paths {
        for flags in [
            &[][..],
            &["-v"],
            &["-vv", "--skip-env"],
            &["--verbose", "--ultra-compact"],
        ] {
            let output = rtk(dir.path())
                .args(flags)
                .arg("ya-log")
                .arg(path)
                .args(["--page", "0"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{flags:?}: {stderr}");
            assert!(
                stderr.contains("invalid value '0' for '--page <PAGE>'"),
                "{stderr}"
            );
            assert!(output.stdout.is_empty());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn reads_non_utf8_paths_without_fabricating_a_shell_command() {
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(OsStr::from_bytes(b"nonutf8-\xFF.jsonl"));
    fs::write(&path, "native fragment\n".repeat(17)).unwrap();
    let first = successful(reader(dir.path()).arg(&path).output().unwrap());
    assert!(first.contains("Next page: set --page 2 before the same path."));
    let second = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--page", "2"])
            .output()
            .unwrap(),
    );
    assert!(second.contains("line 17: native"));
}

#[test]
fn searches_decoded_text_nested_metadata_and_native_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("search.jsonl");
    let filler = "界".repeat(12_000);
    let text = format!("{filler}left 漢42.*字 right{filler}\nextra");
    let fixture = [
        String::from("other output"),
        String::new(),
        serde_json::json!({"type": "message", "text": text}).to_string(),
        r#"{"type":"fail","path":"pkg/\u6f2242.*\u5b57"}"#.into(),
        r#"{"type":"slowest_tests","tests":[{"target":{"name":"run/漢42.*字"}}]}"#.into(),
        r#"{"type":"progress","node":{"path":"pkg/漢42.*字","elapsed":0.1}}"#.into(),
        format!("{filler}left 漢42.*字 right{filler}"),
        String::from("漢42 anything 字"),
    ]
    .join("\n");
    fs::write(&path, fixture).unwrap();

    let view = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--search", "漢42.*字"])
            .output()
            .unwrap(),
    );
    for expected in [
        "matches 1–5 of 5",
        "line 3: message | …",
        "line 4: fail | pkg/漢42.*字",
        "line 5: slowest_tests | run/漢42.*字",
        "line 6: progress | pkg/漢42.*字",
        "line 7: native | …",
    ] {
        assert!(view.contains(expected), "{view}");
    }
    assert_eq!(view.matches("left 漢42.*字 right").count(), 2);

    let numeric = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--search", "42"])
            .output()
            .unwrap(),
    );
    assert!(numeric.contains("matches 1–6 of 6"), "{numeric}");
}

#[test]
fn follows_search_continuation_for_literal_paths_and_queries() {
    let dir = tempfile::tempdir().unwrap();
    let path = Path::new("-- saved $name & 'notes’; 100%.jsonl");
    let query = "-'literal’ $(nothing) & *";
    let matching_line = format!("native {query}\n");
    let fixture = format!("no match\n{}", matching_line.repeat(17));
    fs::write(dir.path().join(path), fixture).unwrap();

    let first = successful(
        reader(dir.path())
            .arg(format!("--search={query}"))
            .arg("--")
            .arg(path)
            .output()
            .unwrap(),
    );
    assert!(first.contains("matches 1–16 of 17"), "{first}");
    assert!(first.contains("line 17: native"), "{first}");
    assert!(!first.contains("line 18:"), "{first}");
    let second = follow(dir.path(), &first);
    assert!(second.contains("matches 17–17 of 17"), "{second}");
    assert!(
        second.contains(&format!("line 18: native | native {query}")),
        "{second}"
    );
    assert!(!second.contains("Next page:"), "{second}");
}

#[test]
fn validates_search_options_and_empty_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("search.jsonl");
    fs::write(&path, "other output\n").unwrap();

    let view = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--search", "missing"])
            .output()
            .unwrap(),
    );
    assert!(view.contains("no matching records"));
    for (args, expected) in [
        (&["--search=", "--page", "1"][..], "--search"),
        (
            &["--search", "other", "--line", "1"][..],
            "cannot be used with",
        ),
        (
            &["--search", "other", "--page", "2"][..],
            "search page 2 is past",
        ),
    ] {
        let output = reader(dir.path()).arg(&path).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn searches_across_decoded_newlines_and_paginates_without_raw_controls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multiline.jsonl");
    let query = "one\ntwo";
    let record = serde_json::json!({"type": "message", "text": query});
    fs::write(&path, format!("{record}\n").repeat(17)).unwrap();

    let first = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--search", query])
            .output()
            .unwrap(),
    );
    assert!(first.contains("line 16: message | one\\ntwo"), "{first}");
    assert!(
        first.contains("Next page: set --page 2 for the same search."),
        "{first}"
    );
    let second = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--search", query, "--page", "2"])
            .output()
            .unwrap(),
    );
    assert!(second.contains("line 17: message | one\\ntwo"), "{second}");
}

#[test]
fn filters_exact_top_level_strings_in_physical_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filters.jsonl");
    let fixture = [
        r#"{"type":"future","_Tag2":"a=b","n":"1","text":"ok","data":[{"name":"hit"}]}"#,
        r#"{"type":"future","_Tag2":"a=b","n":1,"text":"hit"}"#,
        r#"{"type":"future","_Tag2":"a=b","meta":{"n":"1"},"text":"hit"}"#,
        r#"{"type":"future","_Tag2":"A=b","n":"1","text":"hit"}"#,
        r#"{"type":"future","_Tag2":"a=bc","n":"1","text":"hit"}"#,
        r#"{"type":"fail","_Tag2":"a\u003db","n":"1","text":"ok"}"#,
        r#"{"type":"progress","stage":""}"#,
        r#"{"type":"progress"}"#,
        r#"{"type":"progress","stage":null}"#,
        r#"{"_Tag2":"a=b","n":"1""#,
        "native _Tag2=a=b n=1 hit",
    ]
    .join("\n");
    fs::write(&path, fixture).unwrap();
    let mut command = reader(dir.path());
    command
        .arg(&path)
        .args(["--where", "_Tag2=a=b", "--where=n=1"]);
    let view = successful(command.output().unwrap());
    assert!(view.contains("matches 1–2 of 2"), "{view}");
    assert!(
        view.find("line 1: unrecognized JSON future").unwrap() < view.find("line 6: fail").unwrap()
    );

    let search = successful(command.args(["--search", "hit"]).output().unwrap());
    assert!(search.contains("matches 1–1 of 1"), "{search}");
    assert!(
        search.contains("line 1: unrecognized JSON | hit"),
        "{search}"
    );
    let none = successful(command.args(["--where", "n=2"]).output().unwrap());
    assert!(none.contains("no matching records"), "{none}");

    let empty = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--where", "stage="])
            .output()
            .unwrap(),
    );
    assert!(empty.contains("matches 1–1 of 1"), "{empty}");
    assert!(empty.contains("line 7: progress"), "{empty}");
}

#[test]
fn matches_each_decoded_text_line_once_even_deep_inside_large_events() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multiline.jsonl");
    let text = format!(
        "{}{}left 漢Hit.*字 right{}\r\n\r\n漢hit.*字\n\u{1b}\t漢Hit.*字 twice 漢Hit.*字\n",
        "other\r\n".repeat(10_000),
        "界".repeat(8000),
        "界".repeat(8000)
    );
    let event = format!(
        r#"{{"type":"future","id":18446744073709551616,"text":{}}}"#,
        serde_json::to_string(&text).unwrap()
    );
    let fixture = [
        "native 漢Hit.*字",
        r#"{"text":{"text":"漢Hit.*字"},"advice":"漢Hit.*字"}"#,
        &event,
        r#"{"text":"\u6f22Hit.*字"}"#,
        r#"{"text":"漢Hitabc字"}"#,
        r#"{"text":"漢Hit.*字""#,
    ]
    .join("\r\n");
    fs::write(&path, &fixture).unwrap();

    let view = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--matching-lines", "漢Hit.*字"])
            .output()
            .unwrap(),
    );
    assert!(view.contains("matches 1–3 of 3"), "{view}");
    assert!(
        view.contains("line 3, text line 10001: unrecognized JSON | …"),
        "{view}"
    );
    assert!(view.contains("left 漢Hit.*字 right"), "{view}");
    assert!(
        view.contains(
            r"line 3, text line 10004: unrecognized JSON | \u{1b}\t漢Hit.*字 twice 漢Hit.*字"
        ),
        "{view}"
    );
    assert!(
        view.contains("line 4, text line 1: unrecognized JSON | 漢Hit.*字"),
        "{view}"
    );
    assert!(!view.contains(['\r', '\t', '\x1b']));

    let detail = successful(
        reader(dir.path())
            .arg(&path)
            .args(["--line", "3"])
            .output()
            .unwrap(),
    );
    assert!(detail.contains("18446744073709551616"), "{detail}");
    assert_eq!(fs::read_to_string(&path).unwrap(), fixture);
}

#[test]
fn continues_filtered_searches_and_line_matches_with_literal_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let path = Path::new("-- filter 'log’.jsonl");
    let value = "a='b’ $(nothing)";
    let query = "-'literal’ & *";
    let event =
        serde_json::json!({"type":"message", "path":value, "text":format!("{query}\r\n{query}")});
    let fixture = format!(
        "{}\n{}\n{}\n{}",
        serde_json::json!({"type":"fail","path":value,"text":query}),
        serde_json::json!({"type":"message","path":"other","text":query}),
        serde_json::json!({"type":"message","path":value,"text":"irrelevant"}),
        format!("{event}\n").repeat(17)
    );
    fs::write(dir.path().join(path), fixture).unwrap();

    for (flag, first_count, second_count, target) in [
        (
            "--matching-lines",
            "1–16 of 34",
            "17–32 of 34",
            "line 12, text line 1:",
        ),
        ("--search", "1–16 of 17", "17–17 of 17", "line 20:"),
    ] {
        let first = successful(
            reader(dir.path())
                .args(["--where", "type=message"])
                .arg(format!("--where=path={value}"))
                .arg(format!("{flag}={query}"))
                .arg("--")
                .arg(path)
                .output()
                .unwrap(),
        );
        assert!(first.contains(first_count), "{first}");
        assert!(!first.contains(target), "{first}");
        let second = follow(dir.path(), &first);
        assert!(second.contains(second_count), "{second}");
        assert!(second.contains(target), "{second}");
        if flag == "--matching-lines" {
            let last = follow(dir.path(), &second);
            assert!(last.contains("33–34 of 34"), "{last}");
            assert!(last.contains("line 20, text line 2:"), "{last}");
            assert!(!last.contains("Next page:"), "{last}");
        }
    }
}

#[test]
fn avoids_unsafe_or_oversized_continuations_for_filters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    for value in ["a\nb".to_owned(), "x".repeat(2000)] {
        let event = serde_json::json!({"key":value, "text":"match"});
        fs::write(&path, format!("{event}\n").repeat(17)).unwrap();
        let mut command = reader(dir.path());
        command.arg(&path).arg(format!("--where=key={value}"));
        let first = successful(command.output().unwrap());
        assert!(
            first.contains("Next page: set --page 2 for the same search."),
            "{first}"
        );
        assert!(!first.contains(&value), "{first}");
        let second = successful(command.args(["--page", "2"]).output().unwrap());
        assert!(second.contains("matches 17–17 of 17"), "{second}");
    }
}

#[test]
fn validates_filter_syntax_and_mutually_exclusive_views() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.jsonl");
    fs::write(&path, b"").unwrap();
    for flags in [
        &["--where="][..],
        &["--where", "field"],
        &["--where", "=foo"],
        &["--where", "9n=x"],
        &["--where", "é=x"],
        &["--where", "k.z=x"],
        &["--where", "field =x"],
        &["--matching-lines="],
        &["--matching-lines", "one\ntwo"],
        &["--matching-lines", "one\rtwo"],
        &["--matching-lines=x", "--search=x"],
        &["--line=1", "--where=k=x"],
        &["--line=1", "--matching-lines=x"],
        &["--brief"],
        &["--progress", "--page=1"],
        &["--progress", "--line=1"],
        &["--progress", "--search=x"],
        &["--progress", "--where=k=x"],
        &["--progress", "--matching-lines=x"],
    ] {
        let output = reader(dir.path()).arg(&path).args(flags).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{flags:?} {output:?}");
        assert!(output.stdout.is_empty());
    }
    let mut command = reader(dir.path());
    command.arg(&path).arg("--matching-lines=missing");
    assert!(successful(command.output().unwrap()).contains("no matching text lines"));
    let output = command.arg("--page=2").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("search page 2 is past"));
}

#[test]
fn line_queries_keep_valid_strings_beside_out_of_range_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events");
    let row = r#"{"type":"message","text":"hit 12\u202efoo\u2028bar","id":1e9999}"#;
    fs::write(&path, format!("{row}\n").repeat(17)).unwrap();
    let page = successful(
        reader(dir.path())
            .args(["--where", "type=message", "--matching-lines", "hit"])
            .arg(&path)
            .output()
            .unwrap(),
    );
    assert!(page.contains("of 17"));
    assert!(page.contains("hit 12"));
    assert!(!page.contains(['\u{202e}', '\u{2028}']));
    let page = successful(
        reader(dir.path())
            .args(["--matching-lines", "\u{202e}"])
            .arg(&path)
            .output()
            .unwrap(),
    );
    assert!(page.contains("set --page 2"));
    assert!(!page.contains('\u{202e}'));
    for id in ["9007199254740993.0", "1e-500", "1e9999"] {
        fs::write(&path, row.replace("1e9999", id)).unwrap();
        let body = successful(
            reader(dir.path())
                .args(["--line", "1"])
                .arg(&path)
                .output()
                .unwrap(),
        );
        assert!(body.contains(id));
    }
}
