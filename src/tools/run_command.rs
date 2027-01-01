//! `run_command`: run one program with an argv, no shell, in a directory
//! inside the working directory, with the hook runner's scrubbed
//! environment, a timeout, and bounded output.
//!
//! The model receives the exit code, then stdout and stderr as separate
//! sections. Nothing about the process is interpreted: a non-zero exit is a
//! successful tool call whose content says `exit N`.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub(super) const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub(super) const MAX_TIMEOUT_SECS: u64 = 600;
/// Per-stream cap; the two streams together stay under `read_file`'s cap.
pub(super) const MAX_STREAM_BYTES: usize = 32 * 1024;
/// Argument tokens accepted.
pub(super) const MAX_ARGV: usize = 64;
/// Total argv bytes accepted.
pub(super) const MAX_ARGV_BYTES: usize = 8 * 1024;

/// The two streams as the screen shows them, each capped like `content`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) stdout_cut: bool,
    pub(crate) stderr_cut: bool,
}

/// What ran, for the audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandReport {
    pub(crate) exit_code: Option<i32>,
    pub(crate) duration_ms: u128,
    pub(crate) env_names: Vec<String>,
}

/// The turn was cancelled (`Esc`, a timeout, a signal) while the program ran.
pub(super) const CANCELLED: &str = "command cancelled and killed";
pub(super) const TIMED_OUT: &str = "command timed out and was killed";

/// Why `run` failed, and whether a process ran first. Every failure before
/// `spawn` returns means nothing ran; a kill or a lost wait means something
/// did, and a caller's ledger must say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunError {
    pub(crate) message: &'static str,
    pub(crate) ran: bool,
}

impl RunError {
    fn before(message: &'static str) -> Self {
        Self {
            message,
            ran: false,
        }
    }

    fn after(message: &'static str) -> Self {
        Self { message, ran: true }
    }
}

/// Run `argv` until it exits, its timeout passes, or `cancel` is set. The
/// child leads its own process group on Unix, and a kill takes the whole
/// group, so a program that spawned helpers cannot leave them holding the
/// output pipes open.
pub(crate) enum CommandUpdate {
    Started,
    Stdout(Vec<u8>),
}

pub(super) struct Invocation<'a> {
    pub(super) argv: &'a [String],
    pub(super) cwd: &'a Path,
    pub(super) timeout_secs: u64,
    pub(super) toolchain_env: &'a [String],
    pub(super) protocol_envelope: bool,
}

pub(super) fn collect<O: Send, E: Send>(
    invocation: Invocation<'_>,
    cancel: &AtomicBool,
    mut report: impl FnMut(CommandUpdate),
    read_stdout: impl FnOnce(std::process::ChildStdout, std::sync::mpsc::Sender<Vec<u8>>) -> O + Send,
    read_stderr: impl FnOnce(std::process::ChildStderr) -> E + Send,
) -> Result<(CommandReport, O, E), RunError> {
    let Invocation {
        argv,
        cwd,
        timeout_secs,
        toolchain_env,
        protocol_envelope,
    } = invocation;
    let (program, args) = argv
        .split_first()
        .ok_or(RunError::before("argv must not be empty"))?;
    if !cwd.is_dir() {
        return Err(RunError::before("not a directory"));
    }
    let mut env = crate::execution::environment::scrub_env(std::env::vars_os(), toolchain_env);
    // The hook runner's marker is not this; name the caller honestly.
    env.retain(|(key, _)| key != "PRE_COMMIT");
    env.push((OsString::from("AHI_TOOL"), OsString::from("run_command")));
    if protocol_envelope {
        env.push((OsString::from("AHI_TOOL_PROTOCOL"), OsString::from("1")));
    }
    let mut env_names: Vec<String> = env
        .iter()
        .filter_map(|(key, _)| key.to_str().map(str::to_string))
        .collect();
    env_names.sort();

    let started = Instant::now();
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new group whose leader is the child, so `kill_tree` reaches
        // everything it starts. The child never reads the terminal (stdin is
        // null), so leaving the foreground group costs it nothing.
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| RunError::before("cannot start the program (not found or not executable)"))?;
    report(CommandUpdate::Started);
    let stdout = child.stdout.take().expect("command stdout is piped");
    let stderr = child.stderr.take().expect("command stderr is piped");
    let (send, pending) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        // Wake the waiter when both drains finish. A process may close its
        // pipes early, so only try_wait can confirm that it has exited.
        let (out_done, drained) = std::sync::mpsc::channel::<()>();
        let err_done = out_done.clone();
        let stdout = scope.spawn(move || {
            let result = read_stdout(stdout, send);
            drop(out_done);
            result
        });
        let stderr = scope.spawn(move || {
            let result = read_stderr(stderr);
            drop(err_done);
            result
        });
        let mut after_eof = None;
        // Coalesce tiny writes. The drain sends only the bounded retained prefix.
        let mut flush = || {
            let bytes: Vec<u8> = pending.try_iter().flatten().collect();
            if !bytes.is_empty() {
                report(CommandUpdate::Stdout(bytes));
            }
        };
        let mut next_update = Instant::now();
        let deadline = started + Duration::from_secs(timeout_secs);
        let mut cancelled = false;
        let status = loop {
            if Instant::now() >= next_update {
                flush();
                next_update = Instant::now() + Duration::from_millis(80);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if cancel.load(Ordering::Relaxed) => {
                    kill_tree(&mut child);
                    cancelled = true;
                    break None;
                }
                Ok(None) if Instant::now() >= deadline => {
                    kill_tree(&mut child);
                    break None;
                }
                Ok(None) => {
                    const POLL: Duration = Duration::from_millis(5);
                    if let Some(delay) = after_eof {
                        thread::sleep(delay);
                        after_eof = Some((delay * 2).min(POLL));
                    } else if matches!(
                        drained.recv_timeout(POLL),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                    ) {
                        after_eof = Some(Duration::from_micros(50));
                    }
                }
                Err(_) => {
                    kill_tree(&mut child);
                    return Err(RunError::after("cannot wait for the program"));
                }
            }
        };
        let out = stdout
            .join()
            .map_err(|_| RunError::after("cannot collect command output"))?;
        let err = stderr
            .join()
            .map_err(|_| RunError::after("cannot collect command output"))?;
        flush();
        let duration_ms = started.elapsed().as_millis();
        let Some(status) = status else {
            return Err(RunError::after(if cancelled {
                CANCELLED
            } else {
                TIMED_OUT
            }));
        };
        let exit_code = status.code();
        let report = CommandReport {
            exit_code,
            duration_ms,
            env_names,
        };
        Ok((report, out, err))
    })
}

#[cfg(all(test, unix))]
#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    argv: &[String],
    cwd: &Path,
    timeout_secs: u64,
    toolchain_env: &[String],
    protocol_envelope: bool,
    diagnostics: Option<(&super::diagnostics::Request, &Path)>,
    cancel: &AtomicBool,
    report: impl FnMut(CommandUpdate),
) -> Result<(String, CommandReport, CommandOutput), RunError> {
    run_with_content_mode(
        argv,
        cwd,
        timeout_secs,
        toolchain_env,
        protocol_envelope,
        diagnostics,
        true,
        cancel,
        report,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_with_content_mode(
    argv: &[String],
    cwd: &Path,
    timeout_secs: u64,
    toolchain_env: &[String],
    protocol_envelope: bool,
    diagnostics: Option<(&super::diagnostics::Request, &Path)>,
    build_content: bool,
    cancel: &AtomicBool,
    report: impl FnMut(CommandUpdate),
) -> Result<(String, CommandReport, CommandOutput), RunError> {
    let capture = diagnostics
        .filter(|_| super::diagnostics::retain_logs())
        .map(|(_, cache)| super::diagnostics::Capture::create(cache))
        .transpose()
        .map_err(|_| RunError::before("cannot create private command diagnostic log"))?;
    let log = |name| {
        capture
            .as_ref()
            .map(|capture| capture.stream(name))
            .transpose()
            .map_err(|_| RunError::before("cannot open private command diagnostic log"))
    };
    let stdout_log = log("stdout.log")?;
    let stderr_log = log("stderr.log")?;
    let (report, (out, out_cut, out_complete), (err, err_cut, err_complete)) = collect(
        Invocation {
            argv,
            cwd,
            timeout_secs,
            toolchain_env,
            protocol_envelope,
        },
        cancel,
        report,
        |stdout, send| {
            drain(
                stdout,
                diagnostics.is_none().then_some(send),
                stdout_log,
                diagnostics.is_some(),
            )
        },
        |stderr| drain(stderr, None, stderr_log, diagnostics.is_some()),
    )?;
    let exit_code = report.exit_code;
    if let Some((request, _)) = diagnostics {
        if !out_complete || !err_complete {
            return Err(RunError::after(
                "cannot retain complete command diagnostic log",
            ));
        }
        let streams = CommandOutput {
            stdout: into_utf8_lossy(out),
            stderr: into_utf8_lossy(err),
            stdout_cut: out_cut,
            stderr_cut: err_cut,
        };
        let content = super::diagnostics::report(capture, request, argv, cwd, exit_code, streams)
            .map_err(|_| RunError::after("cannot read command diagnostic log"))?;
        let output = CommandOutput {
            stdout: content.clone(),
            stderr: String::new(),
            stdout_cut: false,
            stderr_cut: false,
        };
        return Ok((content, report, output));
    }
    let out_was_empty = out.is_empty();
    let err_was_empty = err.is_empty();
    let output = CommandOutput {
        stdout: into_utf8_trimmed(out),
        stderr: into_utf8_trimmed(err),
        stdout_cut: out_cut,
        stderr_cut: err_cut,
    };
    let content = if build_content {
        format_content(exit_code, &output, out_was_empty, err_was_empty)
    } else {
        String::new()
    };
    Ok((content, report, output))
}

pub(super) fn format_content(
    exit_code: Option<i32>,
    output: &CommandOutput,
    out_was_empty: bool,
    err_was_empty: bool,
) -> String {
    let mut content = match exit_code {
        Some(code) => format!("exit {code}"),
        None => "exit (killed by signal)".to_string(),
    };
    section(
        &mut content,
        "stdout",
        &output.stdout,
        out_was_empty,
        output.stdout_cut,
    );
    section(
        &mut content,
        "stderr",
        &output.stderr,
        err_was_empty,
        output.stderr_cut,
    );
    if out_was_empty && err_was_empty {
        content.push_str(" (no output)");
    }
    content
}

fn into_utf8_lossy(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

fn into_utf8_trimmed(bytes: Vec<u8>) -> String {
    let mut text = into_utf8_lossy(bytes);
    let trimmed_len = text.trim_end_matches('\n').len();
    text.truncate(trimmed_len);
    text
}

/// End the child and, on Unix, every process in its group, then reap it.
/// The group goes first so a helper cannot outlive the kill and keep the
/// pipes open; the direct kill is the fallback where groups do not exist.
fn kill_tree(child: &mut Child) {
    ahi_unix::kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Read a pipe to its end, keeping the first `MAX_STREAM_BYTES` and noting
/// whether more arrived. The pipe is drained fully so the child never
/// blocks on a full buffer.
fn drain(
    mut pipe: impl Read,
    live: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    mut log: Option<std::fs::File>,
    diagnostics: bool,
) -> (Vec<u8>, bool, bool) {
    let mut window = diagnostics.then(super::diagnostics::OutputWindow::default);
    let mut kept = Vec::new();
    let mut cut = false;
    let mut complete = true;
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Err(_) => {
                complete = false;
                break;
            }
            Ok(n) => {
                if log
                    .as_mut()
                    .is_some_and(|file| file.write_all(&buffer[..n]).is_err())
                {
                    complete = false;
                    log = None;
                }
                if let Some(window) = &mut window {
                    window.push(&buffer[..n]);
                    continue;
                }
                let room = MAX_STREAM_BYTES.saturating_sub(kept.len());
                if n > room {
                    cut = true;
                }
                let part = &buffer[..n.min(room)];
                kept.extend_from_slice(part);
                if let Some(sender) = &live {
                    if !part.is_empty() {
                        let _ = sender.send(part.to_vec());
                    }
                }
            }
        }
    }
    let (kept, cut) = window.map_or((kept, cut), |window| window.finish());
    (kept, cut, complete)
}

fn section(content: &mut String, name: &str, text: &str, was_empty: bool, cut: bool) {
    if was_empty {
        return;
    }
    content.push_str("\n--- ");
    content.push_str(name);
    content.push('\n');
    content.push_str(text);
    if cut {
        content.push_str(&format!("\n[{name} truncated at {MAX_STREAM_BYTES} bytes]"));
    }
}

/// Render argv for the approval prompt: tokens separated by spaces, a token
/// with spaces or quotes shown in single quotes, control characters
/// replaced, and the whole cut at 200 characters.
pub(crate) fn render(argv: &[String]) -> String {
    let mut out = String::new();
    for (index, token) in argv.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let clean: String = token
            .chars()
            .map(|c| if c.is_control() { '?' } else { c })
            .collect();
        if clean.is_empty()
            || clean
                .chars()
                .any(|c| c.is_whitespace() || c == '\'' || c == '"')
        {
            out.push('\'');
            out.push_str(&clean.replace('\'', "'\\''"));
            out.push('\'');
        } else {
            out.push_str(&clean);
        }
    }
    if out.chars().count() > 200 {
        let mut cut: String = out.chars().take(200).collect();
        cut.push_str("...");
        return cut;
    }
    out
}

#[cfg(all(test, unix))]
#[test]
fn closing_both_pipes_does_not_complete_the_command() {
    let argv = ["sh", "-c", "exec 1>&- 2>&-; sleep 0.05; exit 7"].map(str::to_owned);
    let (_, report, _) = run(
        &argv,
        Path::new("."),
        5,
        &[],
        false,
        None,
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    assert_eq!(report.exit_code, Some(7));
}
