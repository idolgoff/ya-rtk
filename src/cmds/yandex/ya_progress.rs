//! Inspect a growing or saved ya log without inferring the producer's process state.

use super::{
    ya_jsonl::routine_event_name,
    ya_log::{needs_raw_numbers, unsafe_control},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

const WINDOW: u64 = 256 * 1024;

pub fn run(path: &Path, brief: bool) -> Result<()> {
    let output = snapshot(path, brief).with_context(|| format!("ya progress log {path:?}"))?;
    // escape non-ASCII line separators and terminal controls left literal by serde_json
    let mut safe = String::new();
    for ch in output.chars() {
        if unsafe_control(ch) {
            write!(safe, "\\u{:04x}", ch as u32)?;
        } else {
            safe.push(ch);
        }
    }
    writeln!(io::stdout().lock(), "{safe}")?;
    Ok(())
}

fn snapshot(path: &Path, brief: bool) -> Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let info = file.metadata()?;
    ensure!(info.is_file(), "expected a regular file");
    let age = info.modified()?.elapsed().unwrap_or_default().as_secs();
    // include one byte of overlap to distinguish a complete first line from a fragment
    let start = info.len().saturating_sub(WINDOW);
    let offset = start.saturating_sub(1);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(info.len() - offset).read_to_end(&mut bytes)?;
    let tail = if start == 0 {
        &bytes[..]
    } else {
        bytes.splitn(2, |b| *b == b'\n').nth(1).unwrap_or_default()
    };
    Ok(render(tail, age, brief))
}

fn render(tail: &[u8], age: u64, brief: bool) -> String {
    // skip the fragment following the last newline, including syntactically valid partial writes
    let mut view =
        json!({"process":"unknown", "state":"no_recent_progress", "log_age_seconds":age});
    for line in tail.rsplit(|b| *b == b'\n').skip(1) {
        if line.trim_ascii_start().first() != Some(&b'{') {
            continue;
        }
        let Ok(Value::Object(fields)) = serde_json::from_slice(line) else {
            // an undecodable event could start a different run
            break;
        };
        match fields.get("type").and_then(Value::as_str) {
            Some("started") => break,
            Some("finished") => {
                if let Some(code) = fields.get("exit_code").and_then(Value::as_i64) {
                    view["state"] = json!("finished_event");
                    view["exit_code"] = json!(code);
                }
                break;
            }
            Some("progress") => {}
            _ => continue,
        }
        let count = |key| fields.get(key).and_then(Value::as_u64);
        let (Some(stage), Some(done), Some(total)) = (
            fields.get("stage").and_then(Value::as_str),
            count("done"),
            count("total"),
        ) else {
            break;
        };
        if routine_event_name(&fields).is_none()
            || stage.is_empty()
            || stage.chars().count() > 40
            || (fields.contains_key("active") && count("active").is_none())
        {
            break;
        }
        let active = count("active");
        view["state"] = json!("progress");
        view["stage"] = json!(stage);
        view["done"] = json!(done);
        view["total"] = json!(total);
        if let Some(n) = active {
            view["active"] = json!(n);
        }
        if fields.contains_key("node") || fields.contains_key("resources") {
            // retain the original identifiers only when they can be represented exactly
            let raw = String::from_utf8_lossy(line);
            if line.len() > 4096 || needs_raw_numbers(&raw) {
                view["details_omitted"] = json!(true);
            } else {
                for key in ["node", "resources"] {
                    if let Some(value) = fields.get(key) {
                        view[key] = value.clone();
                    }
                }
                // terminal controls can expand to six bytes even in compact JSON
                let encoded = view.to_string();
                let bound =
                    encoded.len() + 5 * encoded.chars().filter(|ch| unsafe_control(*ch)).count();
                if bound > 6144 {
                    let object = view.as_object_mut().unwrap();
                    object.shift_remove("node");
                    object.shift_remove("resources");
                    view["details_omitted"] = json!(true);
                }
            }
        }
        if brief
            && matches!(stage, "build" | "configure")
            && !fields.contains_key("resources")
            && view.get("details_omitted").is_none()
        {
            let suffix = active.map(|n| format!(" active={n}")).unwrap_or_default();
            let node = view
                .get("node")
                .map(|v| format!(" node={v}"))
                .unwrap_or_default();
            return format!(
                "process=unknown last={stage} {done}/{total}{suffix} log_age={age}s{node}"
            );
        }
        break;
    }
    view.to_string()
}
