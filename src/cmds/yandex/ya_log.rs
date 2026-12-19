//! Read, index or search a saved ya log.

use super::{
    source_lines::native_failure,
    ya_jsonl::{has_wide_integer, routine_event_name},
};
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, Write as _};
use std::path::Path;

const INDEX_ROWS: usize = 16;
const SEARCH_PREVIEW_BYTES: usize = 152;
const DETAIL_BYTES: usize = 8 * 1024;
const COMMAND_BYTES: usize = 1024;
const PRIORITIES: usize = 4;

#[derive(Clone, Debug)]
pub struct FieldFilter {
    field: String,
    value: String,
}

impl std::str::FromStr for FieldFilter {
    type Err = &'static str;

    fn from_str(arg: &str) -> Result<Self, Self::Err> {
        let (field, value) = arg.split_once('=').ok_or("expected FIELD=VALUE")?;
        let mut bytes = field.bytes();
        if !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err("expected a field matching [A-Za-z_][A-Za-z0-9_]*");
        }
        Ok(Self {
            field: field.to_owned(),
            value: value.to_owned(),
        })
    }
}

pub fn line_literal(arg: &str) -> Result<String, &'static str> {
    if arg.is_empty() || arg.contains(['\r', '\n']) {
        return Err("expected a nonempty single-line literal");
    }
    Ok(arg.to_owned())
}

pub struct Query<'a> {
    pub filters: &'a [FieldFilter],
    pub search: Option<&'a str>,
    pub matching_lines: Option<&'a str>,
}

pub fn run(path: &Path, line: Option<usize>, query: Query<'_>, page: usize) -> Result<()> {
    let view = read(path, line, &query, page).with_context(|| format!("saved ya log {path:?}"))?;
    io::stdout().lock().write_all(view.as_bytes())?;
    Ok(())
}

fn read(path: &Path, line: Option<usize>, query: &Query<'_>, page: usize) -> Result<String> {
    if !fs::metadata(path)?.is_file() {
        bail!("expected a regular file");
    }
    let mut reader = BufReader::new(File::open(path)?);
    if let Some(line) = line {
        detail(&mut reader, path, line, page)
    } else if query.filters.is_empty() && query.search.is_none() && query.matching_lines.is_none() {
        index(&mut reader, path, page)
    } else {
        search_index(&mut reader, path, query, page)
    }
}

fn index(reader: &mut BufReader<File>, path: &Path, page: usize) -> Result<String> {
    let mut counts = [0; PRIORITIES];
    scan(reader, |_, record| {
        if let Some(priority) = record.priority {
            counts[priority] += 1;
        }
    })?;
    let count: usize = counts.iter().sum();
    let pages = count.div_ceil(INDEX_ROWS).max(1);
    if page > pages {
        bail!("index page {page} is past the end ({pages} pages)");
    }
    if count == 0 {
        return Ok(
            "Ya log index: no diagnostic records. Use --line to inspect a physical line.\n".into(),
        );
    }

    // A second pass selects this window without retaining records from other
    // pages. Entries of the same priority stay in physical line order.
    reader.rewind()?;
    let start = (page - 1) * INDEX_ROWS;
    let end = (start + INDEX_ROWS).min(count);
    let mut ranks: [usize; PRIORITIES] =
        std::array::from_fn(|priority| counts[..priority].iter().sum());
    let mut rows: [String; PRIORITIES] = std::array::from_fn(|_| String::new());
    scan(reader, |line, record| {
        if let Some(priority) = record.priority {
            if (start..end).contains(&ranks[priority]) {
                writeln!(rows[priority], "  line {line}: {}", record.preview()).unwrap();
            }
            ranks[priority] += 1;
        }
    })?;
    let mut output = format!(
        "Ya log index — page {page}/{pages}, entries {}–{end} of {count}\n",
        start + 1
    );
    for row in rows {
        output.push_str(&row);
    }
    output.push_str("Use --line N to read a listed physical line.\n");
    if page < pages {
        append_next(&mut output, path, None, page + 1);
    }
    Ok(output)
}

// only use this fallback for text selection, never to present numeric values
fn searchable_fields(raw: &str) -> Option<Map<String, Value>> {
    serde_json::from_str::<serde::de::IgnoredAny>(raw).ok()?;
    let masked = LITERALS.replace_all(raw, |captures: &regex::Captures<'_>| {
        let token = &captures[0];
        if token.starts_with('"') {
            token.to_owned()
        } else {
            "null".to_owned()
        }
    });
    serde_json::from_str(&masked).ok()
}

lazy_static::lazy_static! {
    static ref LITERALS: regex::Regex =
        regex::Regex::new(r#""(?:[^"\\]|\\.)*"|-?[0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?"#).unwrap();
}

// use the exact source when a decimal would be rounded or underflow during rendering
pub(super) fn needs_raw_numbers(raw: &str) -> bool {
    has_wide_integer(raw)
        || LITERALS.find_iter(raw).any(|m| {
            let token = m.as_str();
            !token.starts_with('"')
                && token.contains(['.', 'e', 'E'])
                && serde_json::from_str::<serde_json::Number>(token)
                    .map_or(true, |v| v.to_string() != token)
        })
}

pub(super) fn unsafe_control(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn search_index(
    reader: &mut impl BufRead,
    path: &Path,
    query: &Query<'_>,
    page: usize,
) -> Result<String> {
    let start = (page - 1).saturating_mul(INDEX_ROWS);
    let end = start.saturating_add(INDEX_ROWS);
    let mut count = 0;
    let mut rows = String::new();
    // count every result in file order but render only the requested window
    let mut on_page = || {
        let rank = count;
        count += 1;
        (start..end).contains(&rank)
    };
    scan(reader, |line, mut record| {
        if record.label == "malformed JSON" {
            // a valid event may contain a number outside serde_json's supported range
            if let Some(fields) = searchable_fields(&record.raw) {
                record.fields = Some(fields);
                record.label = "unrecognized JSON";
            }
        }
        if !query
            .filters
            .iter()
            .all(|filter| record.string_field(&filter.field) == Some(filter.value.as_str()))
        {
            return;
        }
        if let Some(literal) = query.matching_lines {
            let Some(text) = record.string_field("text") else {
                return;
            };
            for (i, part) in text.lines().enumerate() {
                let Some(offset) = part.find(literal) else {
                    continue;
                };
                if on_page() {
                    let snippet = search_preview(part, offset, literal.len());
                    writeln!(
                        rows,
                        "  line {line}, text line {}: {} | {snippet}",
                        i + 1,
                        record.label
                    )
                    .unwrap();
                }
            }
        } else if let Some(literal) = query.search {
            let Some((text, offset)) = record.find(literal) else {
                return;
            };
            if on_page() {
                let snippet = search_preview(text, offset, literal.len());
                writeln!(rows, "  line {line}: {} | {snippet}", record.label).unwrap();
            }
        } else if on_page() {
            writeln!(rows, "  line {line}: {}", record.preview()).unwrap();
        }
    })?;
    let pages = count.div_ceil(INDEX_ROWS).max(1);
    if page > pages {
        bail!("search page {page} is past the end ({pages} pages)");
    }
    if count == 0 {
        let unit = if query.matching_lines.is_some() {
            "text lines"
        } else {
            "records"
        };
        return Ok(format!("Ya log search: no matching {unit}.\n"));
    }
    let end = end.min(count);
    let mut output = format!(
        "Ya log search — page {page}/{pages}, matches {}–{end} of {count}\n{rows}",
        start + 1
    );
    output.push_str("Use --line N to read a listed physical line.\n");
    if page < pages {
        let next = page + 1;
        if let Some(command) = command_with_search(path, None, Some(next), Some(query)) {
            output.push_str(&format!("Next page: {command}\n"));
        } else {
            output.push_str(&format!(
                "Next page: set --page {next} for the same search.\n"
            ));
        }
    }
    Ok(output)
}

fn scan(reader: &mut impl BufRead, mut visit: impl FnMut(usize, Record<'_>)) -> io::Result<()> {
    let mut raw = Vec::new();
    let mut line = 0;
    while reader.read_until(b'\n', &mut raw)? != 0 {
        line += 1;
        visit(line, Record::decode(without_terminator(&raw)));
        raw.clear();
    }
    Ok(())
}

fn detail(reader: &mut impl BufRead, path: &Path, line: usize, page: usize) -> Result<String> {
    for _ in 1..line {
        if reader.skip_until(b'\n')? == 0 {
            bail!("physical line {line} is past the end of the file");
        }
    }
    let mut raw = Vec::new();
    if reader.read_until(b'\n', &mut raw)? == 0 {
        bail!("physical line {line} is past the end of the file");
    }
    let record = Record::decode(without_terminator(&raw));
    let label = record.label;
    let body = record.detail()?;
    let body = visible(&body);
    let pages = body.len().div_ceil(DETAIL_BYTES).max(1);
    if page > pages {
        bail!("physical line {line}, page {page} is past the end ({pages} pages)");
    }
    let start = body.floor_char_boundary((page - 1) * DETAIL_BYTES);
    let end = body.floor_char_boundary(page * DETAIL_BYTES);
    let mut output = format!("Ya log physical line {line} ({label}) — page {page}/{pages}\n");
    output.push_str(&body[start..end]);
    if !output.ends_with('\n') {
        output.push('\n');
    }
    if page < pages {
        append_next(&mut output, path, Some(line), page + 1);
    }
    Ok(output)
}

fn without_terminator(raw: &[u8]) -> &[u8] {
    raw.strip_suffix(b"\r\n")
        .or_else(|| raw.strip_suffix(b"\n"))
        .unwrap_or(raw)
}

struct Record<'a> {
    label: &'static str,
    priority: Option<usize>,
    raw: Cow<'a, str>,
    fields: Option<Map<String, Value>>,
}

impl<'a> Record<'a> {
    fn decode(bytes: &'a [u8]) -> Self {
        let raw = String::from_utf8_lossy(bytes);
        let mut fields = None;
        let (label, priority) = if matches!(raw, Cow::Owned(_)) {
            ("invalid UTF-8", Some(3))
        } else if raw.trim_start().starts_with('{') {
            fields = serde_json::from_slice::<Map<String, Value>>(bytes).ok();
            match fields.as_ref() {
                None => ("malformed JSON", Some(3)),
                Some(fields) => match fields.get("type").and_then(Value::as_str) {
                    Some("fail") => ("fail", Some(0)),
                    Some("finished") => ("finished", Some(1)),
                    Some("message")
                        if fields.get("severity").and_then(Value::as_str) == Some("error") =>
                    {
                        ("message", Some(0))
                    }
                    Some("message") => ("message", Some(2)),
                    Some("tests") => ("tests", Some(2)),
                    Some("slowest_tests") => ("slowest_tests", Some(2)),
                    Some("started" | "progress") => match routine_event_name(fields) {
                        Some(name) => (name, None),
                        None => ("unrecognized JSON", Some(3)),
                    },
                    _ => ("unrecognized JSON", Some(3)),
                },
            }
        } else if native_failure(&raw).is_some() {
            ("native", Some(0))
        } else if raw.trim().is_empty() {
            ("blank", None)
        } else {
            ("native", Some(3))
        };
        Self {
            label,
            priority,
            raw,
            fields,
        }
    }

    fn string_field(&self, key: &str) -> Option<&str> {
        self.fields.as_ref()?.get(key)?.as_str()
    }

    fn preview(&self) -> String {
        let mut output = self.label.to_owned();
        let text = if let Some(fields) = &self.fields {
            let context = if self.label == "unrecognized JSON" {
                fields.get("type").and_then(Value::as_str)
            } else {
                ["path", "name", "category", "severity"]
                    .iter()
                    .find_map(|key| fields.get(*key).and_then(Value::as_str))
            };
            if let Some(context) = context {
                write!(output, " {}", preview(context, 80)).unwrap();
            }
            fields
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
        } else {
            &self.raw
        };
        if !text.trim().is_empty() {
            write!(output, " | {}", preview(text, 152)).unwrap();
        }
        output
    }

    fn find(&self, query: &str) -> Option<(&str, usize)> {
        if let Some(fields) = &self.fields {
            fields
                .values()
                .find_map(|value| find_in_value(value, query))
        } else {
            self.raw
                .find(query)
                .map(|offset| (self.raw.as_ref(), offset))
        }
    }

    fn detail(self) -> Result<Cow<'a, str>> {
        let Some(mut fields) = self.fields else {
            return Ok(self.raw);
        };
        if needs_raw_numbers(&self.raw) {
            return Ok(self.raw);
        }
        let mut detail = String::new();
        for key in ["text", "advice"] {
            if let Some(text) = fields.get(key).and_then(Value::as_str) {
                writeln!(detail, "{key}\n{text}").unwrap();
                fields.shift_remove(key);
            }
        }
        detail.push_str(&serde_json::to_string_pretty(&fields)?);
        Ok(Cow::Owned(detail))
    }
}

fn find_in_value<'a>(value: &'a Value, query: &str) -> Option<(&'a str, usize)> {
    match value {
        Value::String(text) => text.find(query).map(|offset| (text.as_str(), offset)),
        Value::Array(values) => values.iter().find_map(|value| find_in_value(value, query)),
        Value::Object(fields) => fields
            .values()
            .find_map(|value| find_in_value(value, query)),
        _ => None,
    }
}

fn search_preview(text: &str, offset: usize, match_len: usize) -> String {
    let (before, matched_and_after) = text.split_at(offset);
    let (matched, after) = matched_and_after.split_at(match_len);
    let budget = SEARCH_PREVIEW_BYTES - 2 * '…'.len_utf8();
    let (matched_len, remaining) = fit_snippet(matched.chars(), budget);
    let (left_len, left_remaining) = fit_snippet(before.chars().rev(), remaining / 2);
    let (right_len, _) = if matched_len == match_len {
        fit_snippet(after.chars(), remaining - remaining / 2 + left_remaining)
    } else {
        (0, 0)
    };
    let mut output = String::new();
    if left_len < before.len() {
        output.push('…');
    }
    let snippet = &text[offset - left_len..offset + matched_len + right_len];
    for ch in snippet.chars() {
        if unsafe_control(ch) {
            output.extend(ch.escape_default());
        } else {
            output.push(ch);
        }
    }
    if matched_len < match_len || right_len < after.len() {
        output.push('…');
    }
    output
}

fn fit_snippet(chars: impl Iterator<Item = char>, mut remaining: usize) -> (usize, usize) {
    let mut bytes = 0;
    for ch in chars {
        let width = if unsafe_control(ch) {
            ch.escape_default().count()
        } else {
            ch.len_utf8()
        };
        if width > remaining {
            break;
        }
        remaining -= width;
        bytes += ch.len_utf8();
    }
    (bytes, remaining)
}

fn preview(text: &str, max_bytes: usize) -> String {
    let first = text.lines().next().unwrap_or_default();
    let prefix = visible(&first[..first.floor_char_boundary(max_bytes)]);
    if first.len() == text.len() && first.len() <= max_bytes && prefix.len() <= max_bytes {
        prefix.into_owned()
    } else {
        let end = prefix.floor_char_boundary(max_bytes - '…'.len_utf8());
        format!("{}…", &prefix[..end])
    }
}

fn visible(text: &str) -> Cow<'_, str> {
    let escape = |ch: char| unsafe_control(ch) && !matches!(ch, '\n' | '\t');
    if !text.chars().any(escape) {
        return Cow::Borrowed(text);
    }
    let mut output = String::new();
    for ch in text.chars() {
        if escape(ch) {
            output.extend(ch.escape_default());
        } else {
            output.push(ch);
        }
    }
    Cow::Owned(output)
}

pub(super) fn view_command(
    path: &Path,
    line: Option<usize>,
    page: Option<usize>,
) -> Option<String> {
    command_with_search(path, line, page, None)
}

fn command_with_search(
    path: &Path,
    line: Option<usize>,
    page: Option<usize>,
    query: Option<&Query<'_>>,
) -> Option<String> {
    let executable = quote_arg(std::env::current_exe().ok()?.to_str()?)?;
    let path = quote_arg(path.to_str()?)?;
    let invoke = if cfg!(windows) { "& " } else { "" };
    let mut command = format!("{invoke}{executable} ya-log");
    if let Some(line) = line {
        write!(command, " --line {line}").unwrap();
    }
    if let Some(query) = query {
        for filter in query.filters {
            if filter.field.len() + filter.value.len() > COMMAND_BYTES {
                return None;
            }
            let arg = format!("{}={}", filter.field, filter.value);
            push_literal(&mut command, "--where", &arg)?;
        }
        if let Some(literal) = query.search {
            push_literal(&mut command, "--search", literal)?;
        }
        if let Some(literal) = query.matching_lines {
            push_literal(&mut command, "--matching-lines", literal)?;
        }
    }
    if let Some(page) = page {
        write!(command, " --page {page}").unwrap();
    }
    write!(command, " -- {path}").unwrap();
    (command.len() <= COMMAND_BYTES).then_some(command)
}

fn push_literal(command: &mut String, flag: &str, literal: &str) -> Option<()> {
    if literal.len() > COMMAND_BYTES || (cfg!(windows) && literal.contains('"')) {
        return None;
    }
    write!(command, " {flag}={}", quote_arg(literal)?).ok()?;
    (command.len() <= COMMAND_BYTES).then_some(())
}

fn quote_arg(arg: &str) -> Option<String> {
    if arg.is_empty() || arg.chars().any(unsafe_control) {
        return None;
    }
    let quoted = if cfg!(windows) {
        // PowerShell single-quoted strings use doubled apostrophes.
        if arg.contains(['‚', '‛']) {
            return None;
        }
        arg.replace('\'', "''")
            .replace('‘', "‘‘")
            .replace('’', "’’")
    } else {
        arg.replace('\'', "'\\''")
    };
    Some(format!("'{quoted}'"))
}

fn append_next(output: &mut String, path: &Path, line: Option<usize>, page: usize) {
    if let Some(command) = view_command(path, line, Some(page)) {
        writeln!(output, "Next page: {command}").unwrap();
    } else {
        writeln!(output, "Next page: set --page {page} before the same path.").unwrap();
    }
}
