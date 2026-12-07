//! Shared command execution skeleton for filter modules.

use anyhow::{Context, Result};
use std::process::Command;

use crate::core::stream::{self, FilterMode, StdinMode, StreamFilter};
use crate::core::tracking;

/// Compose `filtered` with an optional recovery `hint`, cap the total at `raw`
/// (never emit more tokens than the command), print it, and return what was
/// emitted so the caller tracks exactly that.
pub fn emit_guarded(filtered: &str, hint: Option<&str>, raw: &str) -> String {
    emit_guarded_with_newline(filtered, hint, raw, true)
}

fn emit_guarded_with_newline(
    filtered: &str,
    hint: Option<&str>,
    raw: &str,
    append_newline: bool,
) -> String {
    let body = match hint {
        Some(h) if !append_newline && filtered.ends_with('\n') => format!("{filtered}{h}\n"),
        Some(h) => format!("{}\n{}", filtered, h),
        None => filtered.to_string(),
    };
    let shown = crate::core::guard::never_worse(raw, &body).to_string();
    if append_newline {
        println!("{}", shown);
    } else {
        print!("{}", shown);
    }
    shown
}

pub fn print_with_hint(
    filtered: &str,
    tee_raw: &str,
    guard_raw: &str,
    tee_label: &str,
    exit_code: i32,
) -> String {
    let hint = crate::core::tee::tee_and_hint(tee_raw, tee_label, exit_code);
    emit_guarded(filtered, hint.as_deref(), guard_raw)
}

#[derive(Default)]
pub struct RunOptions<'a> {
    pub tee_label: Option<&'a str>,
    pub source_hint: Option<fn(&str, &crate::core::tee::SavedOutput) -> String>,
    pub filter_stdout_only: bool,
    pub skip_filter_on_failure: bool,
    pub capture_exact_output: bool,
    pub no_trailing_newline: bool,
    /// Forward rtk's own stdin to the child process. Needed for commands that
    /// can read from a pipe (e.g. `cat file | rtk wc`); without it the child
    /// gets an empty stdin and reports zero.
    pub inherit_stdin: bool,
}

impl<'a> RunOptions<'a> {
    pub fn with_tee(label: &'a str) -> Self {
        Self {
            tee_label: Some(label),
            ..Default::default()
        }
    }

    pub fn stdout_only() -> Self {
        Self {
            filter_stdout_only: true,
            ..Default::default()
        }
    }

    /// Add recovery locations after a streamed command has finished capture.
    /// The formatter is pure: its path is prospective and must not be read.
    /// A selected hint is emitted only after its pending capture is persisted.
    pub fn source_hint(
        mut self,
        formatter: fn(&str, &crate::core::tee::SavedOutput) -> String,
    ) -> Self {
        self.source_hint = Some(formatter);
        self
    }

    pub fn tee(mut self, label: &'a str) -> Self {
        self.tee_label = Some(label);
        self
    }

    pub fn early_exit_on_failure(mut self) -> Self {
        self.skip_filter_on_failure = true;
        self
    }

    /// Only filter complete UTF-8 stdout from a command with no stderr.
    /// Forward all other output byte-for-byte on the original streams.
    pub fn capture_exact_output(mut self) -> Self {
        self.capture_exact_output = true;
        self
    }

    pub fn no_trailing_newline(mut self) -> Self {
        self.no_trailing_newline = true;
        self
    }

    pub fn inherit_stdin(mut self) -> Self {
        self.inherit_stdin = true;
        self
    }
}

pub type CaptureFilter<'a> = Box<dyn Fn(&str) -> String + 'a>;
pub type ExitAwareCaptureFilter<'a> = Box<dyn Fn(&str, i32) -> String + 'a>;

pub enum RunMode<'a> {
    Filtered(CaptureFilter<'a>),
    FilteredWithExit(ExitAwareCaptureFilter<'a>),
    Streamed(Box<dyn StreamFilter + 'a>),
    Passthrough,
}

fn run_captured_filter<F>(
    mut cmd: Command,
    tool_name: &str,
    cmd_label: &str,
    filter_fn: F,
    opts: RunOptions<'_>,
    timer: tracking::TimedExecution,
) -> Result<i32>
where
    F: Fn(&str, i32) -> String,
{
    let mut exact;
    let normalized;
    let rtk_label = format!("rtk {}", cmd_label);
    let (exit_code, raw, raw_stdout) = if opts.capture_exact_output {
        exact = stream::exec_capture_exact(&mut cmd, opts.inherit_stdin)
            .with_context(|| format!("Failed to run {}", tool_name))?;
        let exit_code = exact.exit_code;
        let skip_on_failure = opts.skip_filter_on_failure && exit_code != 0;
        let filter_input = exact
            .stdout
            .text()
            .filter(|_| !skip_on_failure && exact.stderr.total_bytes == 0);
        if let Some(stdout) = filter_input {
            (exit_code, stdout, stdout)
        } else {
            exact.replay()?;
            let stdout_bytes = exact.stdout.total_bytes;
            let raw_bytes = stdout_bytes.saturating_add(exact.stderr.total_bytes);
            if let Some(label) = opts.tee_label.filter(|_| !skip_on_failure) {
                if let Ok(reader) = exact.reader() {
                    crate::core::tee::tee_raw_bytes(
                        reader,
                        stdout_bytes,
                        raw_bytes,
                        label,
                        exit_code,
                    );
                }
            }
            timer.track_bytes(cmd_label, &rtk_label, raw_bytes, raw_bytes);
            return Ok(exit_code);
        }
    } else {
        let stdin_mode = if opts.inherit_stdin {
            StdinMode::Inherit
        } else {
            StdinMode::Null
        };
        normalized = stream::run_streaming(&mut cmd, stdin_mode, FilterMode::CaptureOnly)
            .with_context(|| format!("Failed to run {}", tool_name))?;
        let exit_code = normalized.exit_code;
        if opts.skip_filter_on_failure && exit_code != 0 {
            if !normalized.raw_stdout.trim().is_empty() {
                print!("{}", normalized.raw_stdout);
            }
            if !normalized.raw_stderr.trim().is_empty() {
                eprint!("{}", normalized.raw_stderr);
            }
            timer.track(cmd_label, &rtk_label, &normalized.raw, &normalized.raw);
            return Ok(exit_code);
        }
        (
            exit_code,
            normalized.raw.as_str(),
            normalized.raw_stdout.as_str(),
        )
    };

    let text_to_filter = if opts.filter_stdout_only {
        raw_stdout
    } else {
        raw
    };
    let filtered = filter_fn(text_to_filter, exit_code);

    let hint = opts
        .tee_label
        .and_then(|label| crate::core::tee::tee_and_hint(raw, label, exit_code));
    let shown = emit_guarded_with_newline(
        &filtered,
        hint.as_deref(),
        text_to_filter,
        !opts.no_trailing_newline,
    );

    timer.track(cmd_label, &rtk_label, text_to_filter, &shown);
    Ok(exit_code)
}

pub fn run(
    mut cmd: Command,
    tool_name: &str,
    args_display: &str,
    mode: RunMode<'_>,
    opts: RunOptions<'_>,
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let cmd_label = format!("{} {}", tool_name, args_display);

    match mode {
        RunMode::Filtered(filter_fn) => run_captured_filter(
            cmd,
            tool_name,
            &cmd_label,
            move |text, _| filter_fn(text),
            opts,
            timer,
        ),
        RunMode::FilteredWithExit(filter_fn) => run_captured_filter(
            cmd,
            tool_name,
            &cmd_label,
            move |text, exit_code| filter_fn(text, exit_code),
            opts,
            timer,
        ),
        RunMode::Streamed(filter) => {
            let mut result =
                stream::run_streaming(&mut cmd, StdinMode::Null, FilterMode::Streaming(filter))
                    .with_context(|| format!("Failed to run {}", tool_name))?;

            if let Some(label) = opts.tee_label.filter(|_| !result.tee_handled) {
                let hint = if let Some(formatter) = opts.source_hint {
                    crate::core::tee::prepare_tee_saved(&result.raw, label, result.exit_code)
                        .and_then(|pending| {
                            let saved = pending.saved();
                            [formatter(&result.raw, saved), saved.hint()]
                                .into_iter()
                                .find(|hint| {
                                    result
                                        .filtered_bytes
                                        .saturating_add(hint.len() + 1)
                                        .div_ceil(4)
                                        <= result.raw_bytes.div_ceil(4)
                                })
                                .and_then(|hint| pending.persist().map(|_| hint))
                        })
                } else {
                    crate::core::tee::tee_and_hint(&result.raw, label, result.exit_code)
                };
                if let Some(hint) = hint {
                    println!("{}", hint);
                    result.filtered_bytes = result.filtered_bytes.saturating_add(hint.len() + 1);
                }
            }

            timer.track_bytes(
                &cmd_label,
                &format!("rtk {}", cmd_label),
                result.raw_bytes,
                result.filtered_bytes,
            );
            Ok(result.exit_code)
        }
        RunMode::Passthrough => {
            let result =
                stream::run_streaming(&mut cmd, StdinMode::Inherit, FilterMode::Passthrough)
                    .with_context(|| format!("Failed to run {}", tool_name))?;

            timer.track_passthrough(&cmd_label, &format!("rtk {} (passthrough)", cmd_label));
            Ok(result.exit_code)
        }
    }
}

pub fn run_filtered<F>(
    cmd: Command,
    tool_name: &str,
    args_display: &str,
    filter_fn: F,
    opts: RunOptions<'_>,
) -> Result<i32>
where
    F: Fn(&str) -> String,
{
    run(
        cmd,
        tool_name,
        args_display,
        RunMode::Filtered(Box::new(filter_fn)),
        opts,
    )
}

pub fn run_filtered_with_exit<F>(
    cmd: Command,
    tool_name: &str,
    args_display: &str,
    filter_fn: F,
    opts: RunOptions<'_>,
) -> Result<i32>
where
    F: Fn(&str, i32) -> String,
{
    run(
        cmd,
        tool_name,
        args_display,
        RunMode::FilteredWithExit(Box::new(filter_fn)),
        opts,
    )
}

pub fn run_passthrough(tool: &str, args: &[std::ffi::OsString], verbose: u8) -> Result<i32> {
    if verbose > 0 {
        eprintln!("{} passthrough: {:?}", tool, args);
    }
    let mut cmd = crate::core::utils::resolved_command(tool);
    cmd.args(args);
    let args_str = tracking::args_display(args);
    run(
        cmd,
        tool,
        &args_str,
        RunMode::Passthrough,
        RunOptions::default(),
    )
}

pub fn run_streamed(
    cmd: Command,
    tool_name: &str,
    args_display: &str,
    filter: Box<dyn StreamFilter + '_>,
    opts: RunOptions<'_>,
) -> Result<i32> {
    run(
        cmd,
        tool_name,
        args_display,
        RunMode::Streamed(filter),
        opts,
    )
}
