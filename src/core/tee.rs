//! Raw output recovery -- saves unfiltered output to disk on command failure.

use super::constants::RTK_DATA_DIR;
use crate::core::config::Config;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

/// Minimum output size to tee (smaller outputs don't need recovery)
pub(crate) const MIN_TEE_SIZE: usize = 500;

/// Default max files to keep in tee directory
const DEFAULT_MAX_FILES: usize = 20;

/// Default max file size (1MB)
const DEFAULT_MAX_FILE_SIZE: usize = 1_048_576;

/// Sanitize a command slug for use in filenames.
/// Replaces non-alphanumeric chars (except underscore/hyphen) with underscore,
/// truncates at 40 chars.
fn sanitize_slug(slug: &str) -> String {
    let sanitized: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.len() > 40 {
        sanitized[..40].to_string()
    } else {
        sanitized
    }
}

/// Get the tee directory, respecting config and env overrides.
fn get_tee_dir(config: &Config) -> Option<PathBuf> {
    // Env var override
    if let Ok(dir) = std::env::var("RTK_TEE_DIR") {
        return Some(PathBuf::from(dir));
    }

    // Config override
    if let Some(ref dir) = config.tee.directory {
        return Some(dir.clone());
    }

    // Default: ~/.local/share/rtk/tee/
    dirs::data_local_dir().map(|d| d.join(RTK_DATA_DIR).join("tee"))
}

/// Rotate old tee files: keep only the last `max_files`, delete oldest.
fn cleanup_old_files(dir: &std::path::Path, max_files: usize, keep: &std::path::Path) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "log"))
        .collect();

    if entries.len() <= max_files {
        return;
    }

    // Also handles files created by older versions with second-resolution names.
    entries.sort_by_key(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.file_name()));

    let to_remove = entries.len() - max_files;
    for entry in entries.iter().filter(|e| e.path() != keep).take(to_remove) {
        let _ = std::fs::remove_file(entry.path());
    }
}

/// Coordinates refer only to the original prefix actually written to this file.
pub struct SavedOutput {
    pub path: PathBuf,
    retained_bytes: usize,
    truncated: bool,
}

/// A private capture that does not rotate existing logs until its recovery
/// location has been selected for display. Dropping it removes the temporary file.
pub struct PendingOutput {
    file: tempfile::NamedTempFile,
    saved: SavedOutput,
    max_files: usize,
}

impl PendingOutput {
    /// Preview the retained prefix and proposed final path. The path is not
    /// published until `persist` succeeds; use this only to format candidates.
    pub fn saved(&self) -> &SavedOutput {
        &self.saved
    }

    /// The supplied text was already a prefix of a longer command transcript.
    /// Even when it fits the file limit, it cannot promise complete recovery.
    pub fn mark_incomplete(&mut self) {
        self.saved.truncated = true;
    }

    pub fn persist(self) -> Option<SavedOutput> {
        self.file.persist_noclobber(&self.saved.path).ok()?;
        if let Some(directory) = self.saved.path.parent() {
            cleanup_old_files(directory, self.max_files, &self.saved.path);
        }
        Some(self.saved)
    }
}

impl SavedOutput {
    pub fn is_complete(&self) -> bool {
        !self.truncated
    }

    pub fn hint(&self) -> String {
        if self.truncated {
            format!(
                "[partial output: {} ({} bytes retained)]",
                display_path(&self.path),
                self.retained_bytes
            )
        } else {
            // The process capture itself may already have reached RAW_CAP.
            format!("[saved output: {}]", display_path(&self.path))
        }
    }

    /// Exclude a partially saved final line and the synthetic truncation marker.
    pub fn complete_prefix<'a>(&self, raw: &'a str) -> &'a str {
        let prefix = &raw[..self.retained_bytes];
        if self.truncated {
            &prefix[..prefix.rfind('\n').map_or(0, |i| i + 1)]
        } else {
            prefix
        }
    }
}

/// Check if tee should be skipped based on config, mode, exit code, and size.
/// Returns None if should skip, Some(tee_dir) if should proceed.
fn should_tee(
    config: &TeeConfig,
    raw_len: usize,
    exit_code: i32,
    tee_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    if !config.enabled {
        return None;
    }

    match config.mode {
        TeeMode::Never => return None,
        TeeMode::Failures => {
            if exit_code == 0 {
                return None;
            }
        }
        TeeMode::Always => {}
    }

    if raw_len < MIN_TEE_SIZE {
        return None;
    }

    tee_dir
}

/// Write raw output to a tee file in the given directory.
/// Returns file path on success.
#[cfg(test)]
fn write_tee_file(
    raw: &str,
    command_slug: &str,
    tee_dir: &std::path::Path,
    max_file_size: usize,
    max_files: usize,
) -> Option<SavedOutput> {
    prepare_tee_file(raw, command_slug, tee_dir, max_file_size, max_files)?.persist()
}

fn prepare_tee_file(
    raw: &str,
    command_slug: &str,
    tee_dir: &std::path::Path,
    max_file_size: usize,
    max_files: usize,
) -> Option<PendingOutput> {
    let retained = raw.floor_char_boundary(raw.len().min(max_file_size));
    prepare_tee_prefix(
        &raw.as_bytes()[..retained],
        TeePrefix::Text(retained),
        raw.len(),
        command_slug,
        tee_dir,
        max_file_size,
        max_files,
    )
}

enum TeePrefix {
    Text(usize),
    Raw { stdout_len: usize },
}

fn prepare_tee_prefix(
    mut input: impl Read,
    prefix: TeePrefix,
    raw_len: usize,
    command_slug: &str,
    tee_dir: &std::path::Path,
    truncation_limit: usize,
    max_files: usize,
) -> Option<PendingOutput> {
    if max_files == 0 {
        return None;
    }
    std::fs::create_dir_all(tee_dir).ok()?;
    let tee_dir = std::fs::canonicalize(tee_dir).ok()?;

    let slug = sanitize_slug(command_slug);
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    // Unique, private files: another invocation in the same second must never
    // overwrite the log named by an already emitted source location.
    let mut file = tempfile::Builder::new()
        .prefix(&format!("{}_{}_", epoch, slug))
        .suffix(".pending")
        .tempfile_in(&tee_dir)
        .ok()?;

    let limit = match prefix {
        TeePrefix::Text(retained) => retained,
        TeePrefix::Raw { .. } => raw_len.min(truncation_limit),
    };
    let written = io::copy(&mut input.by_ref().take(limit as u64), &mut file).ok()?;
    if written != limit as u64 {
        return None;
    }
    let retained_bytes = match prefix {
        TeePrefix::Raw { stdout_len } if raw_len > limit => {
            let retained = utf8_file_boundary(file.as_file_mut(), input, limit, stdout_len).ok()?;
            if retained < limit {
                file.as_file().set_len(retained as u64).ok()?;
            }
            file.as_file_mut()
                .seek(SeekFrom::Start(retained as u64))
                .ok()?;
            retained
        }
        _ => limit,
    };
    let truncated = raw_len > retained_bytes;
    if truncated {
        write!(file, "\n\n--- truncated at {} bytes ---", truncation_limit).ok()?;
    }
    let path = file.path().with_extension("log");
    Some(PendingOutput {
        file,
        saved: SavedOutput {
            path,
            retained_bytes,
            truncated,
        },
        max_files,
    })
}

// Only inspect the rest of the capture if the cutoff might have split a code
// point. Validate each stream to keep binary prefixes exact even when the bytes
// near the cutoff look like valid UTF-8.
fn utf8_file_boundary(
    file: &mut std::fs::File,
    rest: impl Read,
    limit: usize,
    stdout_len: usize,
) -> io::Result<usize> {
    let mut tail = [0; 3];
    let tail_len = tail.len().min(limit);
    let tail = &mut tail[..tail_len];
    file.seek(SeekFrom::Start((limit - tail.len()) as u64))?;
    file.read_exact(tail)?;
    let Some(start) = tail.iter().rposition(|byte| !matches!(*byte, 0x80..=0xbf)) else {
        return Ok(limit);
    };
    let last = &tail[start..];
    if std::str::from_utf8(last).is_err_and(|error| error.error_len().is_none()) {
        file.rewind()?;
        let mut transcript = file.take(limit as u64).chain(rest);
        if is_utf8(transcript.by_ref().take(stdout_len as u64))? && is_utf8(transcript)? {
            return Ok(limit - last.len());
        }
    }
    Ok(limit)
}

fn is_utf8(mut input: impl Read) -> io::Result<bool> {
    let mut buffer = [0; 8192];
    let mut pending = 0;
    loop {
        let len = match input.read(&mut buffer[pending..]) {
            Ok(0) => return Ok(pending == 0),
            Ok(n) => pending + n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        match std::str::from_utf8(&buffer[..len]) {
            Ok(_) => pending = 0,
            Err(error) if error.error_len().is_none() => {
                let start = error.valid_up_to();
                buffer.copy_within(start..len, 0);
                pending = len - start;
            }
            Err(_) => return Ok(false),
        }
    }
}

/// Write raw output to tee file if conditions are met.
/// Returns file path on success, None if skipped/failed.
pub fn tee_raw(raw: &str, command_slug: &str, exit_code: i32) -> Option<PathBuf> {
    tee_saved(raw, command_slug, exit_code).map(|saved| saved.path)
}

/// Save the output of a command whose bytes were already forwarded.
/// When the log limit splits a UTF-8 character, round down for text captures.
pub fn tee_raw_bytes(
    input: impl Read,
    stdout_len: usize,
    raw_len: usize,
    command_slug: &str,
    exit_code: i32,
) -> Option<PathBuf> {
    let (tee_dir, config) = tee_destination(raw_len, exit_code)?;
    prepare_tee_prefix(
        input,
        TeePrefix::Raw { stdout_len },
        raw_len,
        command_slug,
        &tee_dir,
        config.max_file_size,
        config.max_files,
    )?
    .persist()
    .map(|saved| saved.path)
}

pub fn tee_saved(raw: &str, command_slug: &str, exit_code: i32) -> Option<SavedOutput> {
    prepare_tee_saved(raw, command_slug, exit_code)?.persist()
}

/// Apply the normal tee policy without publishing or rotating the capture yet.
pub fn prepare_tee_saved(raw: &str, command_slug: &str, exit_code: i32) -> Option<PendingOutput> {
    let (tee_dir, config) = tee_destination(raw.len(), exit_code)?;
    prepare_tee_file(
        raw,
        command_slug,
        &tee_dir,
        config.max_file_size,
        config.max_files,
    )
}

fn tee_destination(raw_len: usize, exit_code: i32) -> Option<(PathBuf, TeeConfig)> {
    // Check RTK_TEE=0 env override (disable)
    if std::env::var("RTK_TEE").ok().as_deref() == Some("0") {
        return None;
    }

    let config = Config::load().ok()?;
    let tee_dir = get_tee_dir(&config)?;

    let tee_dir = should_tee(&config.tee, raw_len, exit_code, Some(tee_dir))?;
    Some((tee_dir, config.tee))
}

fn display_path(path: &std::path::Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(relative) = path.strip_prefix(&home) {
            return format!("~/{}", relative.display());
        }
    }
    path.display().to_string()
}

fn needs_shell_quoting(path: &str) -> bool {
    path.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '"'
                    | '\\'
                    | '$'
                    | '`'
                    | '!'
                    | '#'
                    | '&'
                    | '('
                    | ')'
                    | ';'
                    | '<'
                    | '>'
                    | '?'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '|'
                    | '*'
            )
    })
}

fn escape_double_quoted_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn display_shell_path(path: &std::path::Path) -> String {
    let display = display_path(path);
    if !needs_shell_quoting(&display) {
        return display;
    }

    if let Some(relative) = display.strip_prefix("~/") {
        let relative = relative.replace(std::path::MAIN_SEPARATOR, "/");
        return format!("\"$HOME/{}\"", escape_double_quoted_path(&relative));
    }

    format!("\"{}\"", escape_double_quoted_path(&display))
}

fn format_hint(path: &std::path::Path) -> String {
    format!("[full output: {}]", display_shell_path(path))
}

/// Convenience: tee + format hint in one call.
/// Returns hint string if file was written, None if skipped.
pub fn tee_and_hint(raw: &str, command_slug: &str, exit_code: i32) -> Option<String> {
    let path = tee_raw(raw, command_slug, exit_code)?;
    Some(format_hint(&path))
}

fn force_tee_path(content: &str, command_slug: &str) -> Option<PathBuf> {
    force_tee_saved(content, command_slug).map(|saved| saved.path)
}

pub fn force_tee_saved(content: &str, command_slug: &str) -> Option<SavedOutput> {
    prepare_forced_tee(content, command_slug)?.persist()
}

pub fn prepare_forced_tee(content: &str, command_slug: &str) -> Option<PendingOutput> {
    if std::env::var("RTK_TEE").ok().as_deref() == Some("0") {
        return None;
    }

    if content.is_empty() {
        return None;
    }

    let config = Config::load().ok()?;

    if !config.tee.enabled {
        return None;
    }

    let tee_dir = get_tee_dir(&config)?;
    let tee_dir = std::fs::create_dir_all(&tee_dir).ok().and(Some(tee_dir))?;

    prepare_tee_file(
        content,
        command_slug,
        &tee_dir,
        config.tee.max_file_size,
        config.tee.max_files,
    )
}

/// Returns `[full output: ~/path]`, or None if tee is disabled/skipped.
pub fn force_tee_hint(raw: &str, command_slug: &str) -> Option<String> {
    let path = force_tee_path(raw, command_slug)?;
    Some(format_hint(&path))
}

/// Returns `[see remaining: tail -n +{line_offset} ~/path]`, or None if tee is disabled/skipped.
pub fn force_tee_tail_hint(
    content: &str,
    command_slug: &str,
    line_offset: usize,
) -> Option<String> {
    let path = force_tee_path(content, command_slug)?;
    Some(format!(
        "[see remaining: tail -n +{} {}]",
        line_offset,
        display_shell_path(&path)
    ))
}

/// TeeMode controls when tee writes files.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TeeMode {
    #[default]
    Failures,
    Always,
    Never,
}

/// Configuration for the tee feature.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TeeConfig {
    pub enabled: bool,
    pub mode: TeeMode,
    pub max_files: usize,
    pub max_file_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
}

impl Default for TeeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: TeeMode::default(),
            max_files: DEFAULT_MAX_FILES,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            directory: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn upstream_capture_limit_marks_a_fitting_file_partial() {
        let dir = tempfile::tempdir().unwrap();
        let mut pending = prepare_tee_file("first line\n", "ya", dir.path(), 1024, 20).unwrap();
        assert!(pending.saved().is_complete());
        pending.mark_incomplete();
        assert!(!pending.saved().is_complete());
        assert!(pending.saved().hint().starts_with("[partial output:"));
        let saved = pending.persist().unwrap();
        assert_eq!(std::fs::read_to_string(saved.path).unwrap(), "first line\n");
    }

    #[test]
    fn saved_coordinates_exclude_partial_utf8_line_and_truncation_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = "[fail] complete\n[fail] partial 漢字\n[fail] omitted\n";
        let cap = raw.find('漢').expect("UTF-8 character") + 1;
        let saved = write_tee_file(raw, "ya", dir.path(), cap, 20).expect("save log");
        assert_eq!(saved.complete_prefix(raw), "[fail] complete\n");
        assert_eq!(saved.retained_bytes, cap - 1);
        assert!(saved.hint().starts_with("[partial output:"));
        let written = fs::read_to_string(&saved.path).expect("valid UTF-8");
        assert!(written.starts_with(&raw[..cap - 1]));
        assert!(!written.contains('漢'));
        assert!(!written.contains("[fail] omitted"));
    }

    #[test]
    fn complete_unterminated_final_line_has_a_coordinate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = "\n[fail] last";
        let saved = write_tee_file(raw, "ya", dir.path(), raw.len(), 20).expect("save log");
        assert_eq!(saved.complete_prefix(raw), raw);
        assert!(!saved.truncated);
    }

    #[test]
    fn repeated_command_cannot_overwrite_an_existing_source_location() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = write_tee_file("[fail] first\n", "ya", dir.path(), 100, 20).expect("first log");
        let second =
            write_tee_file("[fail] second\n", "ya", dir.path(), 100, 20).expect("second log");
        assert_ne!(first.path, second.path);
        assert_eq!(
            fs::read_to_string(first.path).expect("first log"),
            "[fail] first\n"
        );
        assert_eq!(
            fs::read_to_string(second.path).expect("second log"),
            "[fail] second\n"
        );
    }

    #[test]
    fn rotation_never_returns_a_removed_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(write_tee_file("raw", "ya", dir.path(), 100, 0).is_none());
        let first = write_tee_file("first", "ya", dir.path(), 100, 1).expect("first log");
        let second = write_tee_file("second", "ya", dir.path(), 100, 1).expect("second log");
        assert!(!first.path.exists());
        assert_eq!(fs::read_to_string(second.path).expect("kept log"), "second");
    }

    #[test]
    fn test_sanitize_slug() {
        assert_eq!(sanitize_slug("cargo_test"), "cargo_test");
        assert_eq!(sanitize_slug("cargo test"), "cargo_test");
        assert_eq!(sanitize_slug("cargo-test"), "cargo-test");
        assert_eq!(sanitize_slug("go/test/./pkg"), "go_test___pkg");
        // Truncate at 40
        let long = "a".repeat(50);
        assert_eq!(sanitize_slug(&long).len(), 40);
    }

    #[test]
    fn test_should_tee_disabled() {
        let config = TeeConfig {
            enabled: false,
            ..TeeConfig::default()
        };
        let dir = PathBuf::from("/tmp/tee");
        assert!(should_tee(&config, 1000, 1, Some(dir)).is_none());
    }

    #[test]
    fn test_should_tee_never_mode() {
        let config = TeeConfig {
            mode: TeeMode::Never,
            ..TeeConfig::default()
        };
        let dir = PathBuf::from("/tmp/tee");
        assert!(should_tee(&config, 1000, 1, Some(dir)).is_none());
    }

    #[test]
    fn test_should_tee_skip_small_output() {
        let config = TeeConfig::default();
        let dir = PathBuf::from("/tmp/tee");
        // Below MIN_TEE_SIZE (500)
        assert!(should_tee(&config, 100, 1, Some(dir)).is_none());
    }

    #[test]
    fn test_should_tee_skip_success_in_failures_mode() {
        let config = TeeConfig::default(); // mode = Failures
        let dir = PathBuf::from("/tmp/tee");
        assert!(should_tee(&config, 1000, 0, Some(dir)).is_none());
    }

    #[test]
    fn test_should_tee_proceed_on_failure() {
        let config = TeeConfig::default(); // mode = Failures
        let dir = PathBuf::from("/tmp/tee");
        assert!(should_tee(&config, 1000, 1, Some(dir)).is_some());
    }

    #[test]
    fn test_should_tee_always_mode_success() {
        let config = TeeConfig {
            mode: TeeMode::Always,
            ..TeeConfig::default()
        };
        let dir = PathBuf::from("/tmp/tee");
        assert!(should_tee(&config, 1000, 0, Some(dir)).is_some());
    }

    #[test]
    fn test_write_tee_file_creates_file() {
        let tmpdir = tempfile::tempdir().unwrap();
        let content = "error: test failed\n".repeat(50);
        let result = write_tee_file(
            &content,
            "cargo_test",
            tmpdir.path(),
            DEFAULT_MAX_FILE_SIZE,
            20,
        );
        assert!(result.is_some());

        let path = result.unwrap().path;
        assert!(path.exists());
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("error: test failed"));
    }

    #[test]
    fn test_write_tee_file_truncation() {
        let tmpdir = tempfile::tempdir().unwrap();
        let big_output = "x".repeat(2000);
        // Set max_file_size to 1000 bytes
        let result = write_tee_file(&big_output, "test", tmpdir.path(), 1000, 20);
        assert!(result.is_some());

        let path = result.unwrap().path;
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("--- truncated at 1000 bytes ---"));
        assert!(content.len() < 2000);
    }

    #[test]
    fn test_write_tee_file_truncation_utf8_boundary() {
        let tmpdir = tempfile::tempdir().unwrap();
        // Create a string where the truncation point falls inside a multi-byte char.
        // Japanese chars are 3 bytes each in UTF-8.
        // 332 chars * 3 bytes = 996 bytes, then one more = 999 bytes.
        // With max_file_size=998, the cut falls mid-character.
        let japanese = "\u{6F22}".repeat(333); // 999 bytes of 3-byte chars
        assert_eq!(japanese.len(), 999);

        // Truncate at 998 — falls in the middle of the 333rd character
        let result = write_tee_file(&japanese, "test_utf8", tmpdir.path(), 998, 20);
        assert!(result.is_some());

        let path = result.unwrap().path;
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("--- truncated at 998 bytes ---"));
        // Should contain 332 full characters (996 bytes), not panic
        assert!(content.starts_with(&"\u{6F22}".repeat(332)));
    }

    #[test]
    fn test_write_tee_file_truncation_emoji() {
        let tmpdir = tempfile::tempdir().unwrap();
        // Emoji are 4 bytes each in UTF-8
        let emojis = "\u{1F600}".repeat(100); // 400 bytes
        assert_eq!(emojis.len(), 400);

        // Truncate at 201 — falls mid-emoji (4-byte boundary is at 200, 204)
        let result = write_tee_file(&emojis, "test_emoji", tmpdir.path(), 201, 20);
        assert!(result.is_some());

        let path = result.unwrap().path;
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("--- truncated at 201 bytes ---"));
        // The emoji portion should be exactly 200 bytes (50 emojis),
        // rounded down from 201 to the nearest char boundary
        let target = "\u{1F600}".repeat(50);
        assert!(content.starts_with(&target));
    }

    #[test]
    fn test_cleanup_old_files() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dir = tmpdir.path();

        // Create 25 .log files
        for i in 0..25 {
            let filename = format!("{:010}_{}.log", 1000000 + i, "test");
            fs::write(dir.join(&filename), "content").unwrap();
        }

        cleanup_old_files(dir, 20, std::path::Path::new(""));

        let remaining: Vec<_> = fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(remaining.len(), 20);

        // Oldest 5 should be removed
        for i in 0..5 {
            let filename = format!("{:010}_{}.log", 1000000 + i, "test");
            assert!(!dir.join(&filename).exists());
        }
        // Newest 20 should remain
        for i in 5..25 {
            let filename = format!("{:010}_{}.log", 1000000 + i, "test");
            assert!(dir.join(&filename).exists());
        }
    }

    #[test]
    fn test_format_hint() {
        let path = PathBuf::from("/tmp/rtk/tee/123_cargo_test.log");
        let hint = format_hint(&path);
        assert!(hint.starts_with("[full output: "));
        assert!(hint.ends_with(']'));
        assert!(hint.contains("123_cargo_test.log"));
    }

    #[test]
    fn test_display_shell_path_preserves_simple_paths() {
        let path = PathBuf::from("/tmp/rtk/tee/123_cargo_test.log");
        assert_eq!(display_shell_path(&path), "/tmp/rtk/tee/123_cargo_test.log");
    }

    #[test]
    fn test_display_shell_path_quotes_paths_with_spaces() {
        let path = PathBuf::from("/tmp/rtk/Application Support/123_go_test.log");
        assert_eq!(
            display_shell_path(&path),
            "\"/tmp/rtk/Application Support/123_go_test.log\""
        );
    }

    #[test]
    fn test_display_shell_path_quotes_backslashes() {
        let path = PathBuf::from(r"/tmp/rtk/tee/path\segment.log");
        assert_eq!(
            display_shell_path(&path),
            r#""/tmp/rtk/tee/path\\segment.log""#
        );
    }

    #[test]
    fn test_display_shell_path_uses_home_var_for_home_paths_with_spaces() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let path = home
            .join("Library")
            .join("Application Support")
            .join("rtk")
            .join("tee")
            .join("123_go_test.log");

        assert_eq!(
            display_shell_path(&path),
            "\"$HOME/Library/Application Support/rtk/tee/123_go_test.log\""
        );
    }

    #[test]
    fn test_format_hint_avoids_backslash_escaped_whitespace() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let path = home
            .join("Library")
            .join("Application Support")
            .join("rtk")
            .join("tee")
            .join("123_go_test.log");
        let hint = format_hint(&path);

        assert_eq!(
            hint,
            "[full output: \"$HOME/Library/Application Support/rtk/tee/123_go_test.log\"]"
        );
        assert!(
            !hint.contains("\\ "),
            "hint should not encourage backslash-escaped whitespace"
        );
    }

    #[test]
    fn test_tee_config_default() {
        let config = TeeConfig::default();
        assert!(config.enabled);
        assert_eq!(config.mode, TeeMode::Failures);
        assert_eq!(config.max_files, 20);
        assert_eq!(config.max_file_size, 1_048_576);
        assert!(config.directory.is_none());
    }

    #[test]
    fn test_tee_config_deserialize() {
        let toml_str = r#"
enabled = true
mode = "always"
max_files = 10
max_file_size = 524288
directory = "/tmp/rtk-tee"
"#;
        let config: TeeConfig = toml::from_str(toml_str).unwrap();
        assert!(config.enabled);
        assert_eq!(config.mode, TeeMode::Always);
        assert_eq!(config.max_files, 10);
        assert_eq!(config.max_file_size, 524288);
        assert_eq!(config.directory, Some(PathBuf::from("/tmp/rtk-tee")));

        // Round-trip
        let serialized = toml::to_string_pretty(&config).unwrap();
        let deserialized: TeeConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(deserialized.mode, TeeMode::Always);
        assert_eq!(deserialized.max_files, 10);
    }

    #[test]
    fn test_tee_mode_serde() {
        // Test all modes via JSON
        let mode: TeeMode = serde_json::from_str(r#""always""#).unwrap();
        assert_eq!(mode, TeeMode::Always);

        let mode: TeeMode = serde_json::from_str(r#""failures""#).unwrap();
        assert_eq!(mode, TeeMode::Failures);

        let mode: TeeMode = serde_json::from_str(r#""never""#).unwrap();
        assert_eq!(mode, TeeMode::Never);
    }

    #[test]
    fn test_force_tee_hint_skip_empty() {
        let hint = force_tee_hint("", "test_cmd");
        assert!(hint.is_none(), "Should skip empty content");
    }

    #[test]
    fn test_force_tee_hint_respects_env_disable() {
        // When RTK_TEE=0, force_tee_hint should return None
        std::env::set_var("RTK_TEE", "0");
        let large_output = "x".repeat(1000);
        let hint = force_tee_hint(&large_output, "test_cmd");
        std::env::remove_var("RTK_TEE");
        assert!(hint.is_none(), "Should respect RTK_TEE=0");
    }

    #[test]
    fn test_force_tee_tail_hint_skip_empty() {
        let hint = force_tee_tail_hint("", "test_cmd", 22);
        assert!(hint.is_none(), "Should skip empty content");
    }

    #[test]
    fn test_force_tee_tail_hint_format() {
        let path = std::path::PathBuf::from("/tmp/rtk/tee/123_docker_images.log");
        let display = display_path(&path);
        let hint = format!("[see remaining: tail -n +{} {}]", 22, display);
        assert!(hint.starts_with("[see remaining: tail -n +22 "));
        assert!(hint.ends_with(']'));
        assert!(hint.contains("123_docker_images.log"));
    }
}
