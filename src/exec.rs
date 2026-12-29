//! One local turn with optional operator files and a stable exit status.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::agent::backend::Selection;
use crate::agent::runtime::{
    Execution, Progress, Runtime, RuntimeError, TurnRequest, CANCEL_GRACE, GRACE, MAX_TIMEOUT_SECS,
};
use crate::directories::Directories;

/// The largest prompt accepted, from any source.
const MAX_PROMPT_BYTES: usize = 1024 * 1024;
/// The turn's bound when `--timeout` is not given.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;

/// The command's exit codes, the one interface besides the result file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Validated successful completion.
    Ok = 0,
    /// The turn failed: transport, protocol, a refusal, tools disabled.
    Turn = 1,
    /// Bad arguments or files: prompt, workdir, result file, digest.
    Usage = 2,
    /// Configuration: `models.json`, an unknown gateway or model.
    Config = 3,
    /// A credential is missing or could not be refreshed.
    Auth = 4,
    /// The policy file is missing or invalid.
    Policy = 5,
    /// The turn was cancelled or timed out.
    Cancelled = 6,
    /// The session store refused: unknown session, used `run_id`, unreadable file.
    Session = 7,
    /// The turn ran but the result file could not be written.
    ResultFile = 8,
}

impl Exit {
    pub fn code(self) -> u8 {
        self as u8
    }

    fn for_kind(kind: &str) -> Self {
        match kind {
            "usage" => Self::Usage,
            "config" => Self::Config,
            "auth" => Self::Auth,
            "policy" => Self::Policy,
            "timeout" | "cancelled" => Self::Cancelled,
            "session" | "conflict" | "not_found" => Self::Session,
            _ => Self::Turn,
        }
    }

    /// The exit for a closed turn's result document.
    fn for_result(doc: &Value) -> Self {
        match doc["status"].as_str() {
            Some("ok") => Self::Ok,
            Some("cancelled" | "timeout") => Self::Cancelled,
            _ => match doc["error"]["kind"].as_str() {
                Some("auth") => Self::Auth,
                Some("policy") => Self::Policy,
                Some("session") => Self::Session,
                _ => Self::Turn,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
}

/// What the command line said.
#[derive(Debug, Clone)]
pub struct Options {
    /// `gateway/model`, optional when `--task` defines a default model or direct execution.
    pub model: Option<String>,
    pub task: Option<String>,
    pub profile: Option<String>,
    pub explain_config: bool,
    pub reads: Vec<String>,
    pub prompt: Option<String>,
    pub prompt_file: Option<PathBuf>,
    pub skills: Vec<String>,
    pub headless: bool,
    pub workdir: Option<PathBuf>,
    pub tools: Option<PathBuf>,
    pub timeout_secs: Option<u64>,
    pub run_id: Option<String>,
    pub prompt_sha256: Option<String>,
    /// Continue a recorded session instead of starting one.
    pub session: Option<String>,
    pub result_file: Option<PathBuf>,
    pub format: Format,
    pub thinking: Option<String>,
    pub check: bool,
    pub verbose: bool,
}

/// Run the command. Returns the exit code; everything a person needs to
/// read is already on stderr, the answer on stdout, the document in the
/// result file.
pub fn run(state: &Directories, options: &Options) -> u8 {
    match execute(state, options) {
        Ok(exit) => exit.code(),
        Err((exit, message)) => {
            eprintln!("error: {message}");
            exit.code()
        }
    }
}

type Outcome<T> = Result<T, (Exit, String)>;

fn usage(message: impl Into<String>) -> (Exit, String) {
    (Exit::Usage, message.into())
}

fn execute(state: &Directories, options: &Options) -> Outcome<Exit> {
    let seconds = options.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    if !(1..=MAX_TIMEOUT_SECS).contains(&seconds) {
        return Err(usage(format!(
            "timeout is whole seconds, 1 to {MAX_TIMEOUT_SECS}"
        )));
    }
    if options
        .task
        .as_deref()
        .is_some_and(|label| !crate::agent::backend::valid_task(label))
    {
        return Err(usage(
            "--task requires 1 to 64 ASCII letters, digits, dots, underscores or hyphens",
        ));
    }
    if options
        .profile
        .as_deref()
        .is_some_and(|name| !crate::agent::backend::valid_task(name))
    {
        return Err(usage(
            "--profile requires 1 to 64 ASCII letters, digits, dots, underscores or hyphens",
        ));
    }
    let (model_id, model_source) = match (&options.model, options.task.as_deref()) {
        (Some(model), _) => (model.clone(), "command_line"),
        (None, Some(task)) => {
            let target = crate::agent::backend::task_target(&state.config, task)
                .map_err(|e| (Exit::Config, e.to_string()))?;
            if let Some(model) = target.model {
                (model, "task")
            } else if target.execution == crate::agent::backend::ExecutionKind::Direct {
                ("local/direct".to_string(), "direct")
            } else {
                return Err(usage(
                    "--model is required unless --task specifies a default model or direct execution",
                ));
            }
        }
        (None, None) => return Err(usage("--model takes gateway/model-id")),
    };
    let selection = crate::agent::backend::parse_selection(&model_id);
    if selection.gateway.is_empty() || selection.model.is_empty() {
        return Err(usage("--model takes gateway/model-id"));
    }
    let resolved = crate::agent::backend::exec_profile(
        &state.config,
        &selection,
        options.task.as_deref(),
        options.profile.as_deref(),
    )
    .map_err(|e| (Exit::Config, e.to_string()))?;
    let thinking_source = if options.thinking.is_some() {
        "command_line"
    } else if resolved.thinking.is_some() {
        "profiles.json"
    } else {
        "model_preference_or_default"
    };
    let mut effective = options.clone();
    for read in &resolved.reads {
        if !effective.reads.contains(read) {
            effective.reads.push(read.clone());
        }
    }
    for skill in &resolved.skills {
        if !effective.skills.contains(skill) {
            effective.skills.push(skill.clone());
        }
    }
    effective.thinking = effective.thinking.or_else(|| resolved.thinking.clone());
    let options = &effective;
    if options.reads.len() > 16
        || options.reads.iter().any(|path| {
            path.is_empty()
                || path.len() > 4096
                || Path::new(path).is_absolute()
                || Path::new(path)
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
        })
    {
        return Err(usage("--read accepts up to 16 workspace-relative paths of 1 to 4096 bytes without parent traversal"));
    }
    if options.skills.len() > crate::skills::MAX_SKILLS {
        return Err(usage("too many explicit --skill requests"));
    }
    if let Some(id) = options
        .skills
        .iter()
        .find(|id| !crate::skills::valid_id(id))
    {
        return Err(usage(format!(
            "invalid --skill {id:?}: expected repo/<skill-name> or operator/<skill-name>"
        )));
    }
    if let Some(level) = &options.thinking {
        if crate::agent::ThinkingLevel::parse(level).is_none() {
            return Err(usage(format!("unknown thinking level `{level}`")));
        }
    }
    if let Some(run_id) = &options.run_id {
        if !crate::session::valid_run_id(run_id) {
            return Err(usage("--run-id is 1 to 64 letters, digits, `-`, or `_`"));
        }
    }
    let workdir = options
        .workdir
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| usage("cannot determine the working directory"))?;
    let workdir = workdir
        .canonicalize()
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            usage(format!(
                "--workdir {} is not a directory",
                workdir.display()
            ))
        })?;
    if options.headless {
        if options.prompt.is_some() {
            return Err(usage(
                "--headless takes the prompt from --prompt-file, not -p",
            ));
        }
        if options.prompt_file.is_none() {
            return Err(usage("--headless requires --prompt-file"));
        }
        if options.result_file.is_none() {
            return Err(usage("--headless requires --result-file"));
        }
    }
    // Operator files live outside the working directory, where the model's
    // tools cannot read or overwrite them.
    for (flag, path) in [
        ("--prompt-file", options.prompt_file.as_deref()),
        ("--result-file", options.result_file.as_deref()),
        ("--tools", options.tools.as_deref()),
    ] {
        if let Some(path) = path {
            if inside(path, &workdir) {
                return Err(usage(format!(
                    "{flag} {} lies inside the working directory; operator files must be outside it",
                    path.display()
                )));
            }
        }
    }
    if let Some(result_file) = &options.result_file {
        if std::fs::symlink_metadata(result_file).is_ok() {
            return Err(usage(format!(
                "--result-file {} already exists; a stale result must not be mistaken for this run's",
                result_file.display()
            )));
        }
    }
    if let Some(tools) = &options.tools {
        crate::agent::check_actions_file(tools, Some(&state.config))
            .map_err(|err| (Exit::Policy, err.to_string()))?;
    }
    let thinking = if options.thinking.is_none() && options.session.is_none() {
        let (level, notice) = crate::agent::thinking::exec_preference(state, &selection);
        if let Some(notice) = notice {
            eprintln!("warning: {notice}");
        }
        Some(level.as_str().to_owned())
    } else {
        options.thinking.clone()
    };
    let direct = resolved.execution == crate::agent::backend::ExecutionKind::Direct;
    if options.check || options.explain_config {
        let effort = if direct {
            None
        } else {
            crate::harness::completion_connection(state, &selection.gateway, &selection.model)
                .and_then(|connection| {
                    crate::agent::backend::check_sampling(
                        resolved.sampling.as_ref(),
                        connection.protocol,
                    )?;
                    let level = thinking.as_deref().unwrap_or("default");
                    connection.check_thinking(level)?;
                    if connection.protocol == crate::harness::Protocol::OpenAiCompletions {
                        Ok(connection.metadata.chat_effort(level)?.map(str::to_owned))
                    } else {
                        Ok(None)
                    }
                })
                .map_err(|err| {
                    (
                        if err.kind() == crate::error::ErrorKind::Auth {
                            Exit::Auth
                        } else {
                            Exit::Config
                        },
                        err.to_string(),
                    )
                })?
        };
        if options.explain_config {
            let mut sampling = serde_json::json!(resolved.sampling);
            if let Some(map) = sampling.as_object_mut() {
                map.remove("thinking_budget");
            }
            let explanation = serde_json::json!({
                "model": model_id,
                "model_source": model_source,
                "profile": resolved.chosen,
                "profile_explicit": options.profile.is_some(),
                "task": options.task,
                "execution": resolved.execution,
                "thinking": thinking,
                "thinking_source": thinking_source,
                "chat_reasoning_effort": effort,
                "thinking_budget": resolved.thinking_budget,
                "sampling": sampling,
                "matched_overrides": resolved.matched,
                "reads": options.reads,
                "skills": options.skills,
                "command": resolved.command.as_ref().and_then(|c| c.argv.first()),
            });
            println!("{explanation}");
            return Ok(Exit::Ok);
        }
        eprintln!("ok: {} resolves and the files are in place", model_id);
        return Ok(Exit::Ok);
    }
    let prompt = read_prompt(options, direct)?;
    let digest = crate::session::sha256_hex(prompt.as_bytes());
    if let Some(given) = &options.prompt_sha256 {
        if !given.eq_ignore_ascii_case(&digest) {
            return Err(usage(
                "the prompt's SHA-256 does not match --prompt-sha256; the file may have arrived changed",
            ));
        }
    }

    let attended =
        !options.headless && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let timeout = Duration::from_secs(seconds);
    let request = TurnRequest {
        mode: Default::default(),
        task: options.task.clone(),
        profile: options.profile.clone(),
        resolved: Some(resolved),
        reads: options.reads.clone(),
        skills: options.skills.clone(),
        prompt,
        run_id: options.run_id.clone(),
        prompt_sha256: Some(digest),
        workdir: Some(workdir.clone()),
        tools: options.tools.clone(),
        timeout: Some(timeout),
        thinking,
        unattended: !attended,
        origin: crate::agent::Origin::Exec,
        client: "ahi exec".to_string(),
    };
    let doc = execute_local(state, options, &selection, request)?;

    let exit = Exit::for_result(&doc);
    if let Some(path) = &options.result_file {
        write_new(path, &format!("{doc:#}\n")).map_err(|err| {
            (
                Exit::ResultFile,
                format!(
                    "the turn ended {} but the result file could not be written: {err}",
                    doc["status"].as_str().unwrap_or("?")
                ),
            )
        })?;
    }
    match options.format {
        Format::Json => {
            println!("{doc:#}");
        }
        Format::Text => {
            if exit == Exit::Ok {
                let text = doc["text"].as_str().unwrap_or_default();
                print!("{text}");
                if !text.ends_with('\n') {
                    println!();
                }
            } else if let Some(message) = doc["error"]["message"].as_str() {
                eprintln!(
                    "turn {}: {message}",
                    doc["status"].as_str().unwrap_or("failed")
                );
            } else {
                eprintln!("turn {}", doc["status"].as_str().unwrap_or("failed"));
            }
        }
    }
    Ok(exit)
}

fn refusal(error: RuntimeError) -> (Exit, String) {
    (Exit::for_kind(error.kind), error.message)
}

fn execute_local(
    state: &Directories,
    options: &Options,
    selection: &Selection,
    request: TurnRequest,
) -> Outcome<Value> {
    let runtime = Runtime::open(state);
    let progress = options.headless || options.verbose;
    let timeout = request
        .timeout
        .unwrap_or(Duration::from_secs(DEFAULT_TIMEOUT_SECS));
    watch_signals(progress);
    let (session, run_id, updates) = match runtime
        .execute(options.session.as_deref(), selection, request)
        .map_err(refusal)?
    {
        Execution::Replayed(result) => {
            if progress {
                eprintln!(
                    "run {} session {} answered from the record",
                    result["run_id"].as_str().unwrap_or_default(),
                    result["session"].as_str().unwrap_or_default()
                );
            }
            return Ok(result);
        }
        Execution::Running {
            session,
            run_id,
            progress,
        } => (session, run_id, progress),
    };
    if progress {
        eprintln!("run {run_id} session {session} started");
    }
    let deadline = Instant::now() + timeout + GRACE + CANCEL_GRACE;
    let mut cancelled = false;
    loop {
        if !cancelled {
            if let Some(signal) = ahi_unix::received() {
                eprintln!("{}: cancelling run {run_id}", signal.name());
                cancelled = true;
                let _ = runtime.cancel(&session, &run_id);
            }
        }
        match updates.recv_timeout(Duration::from_millis(100)) {
            Ok(Progress::Finished(result)) => return Ok(result),
            Ok(Progress::Tool {
                name,
                preview,
                exit_code,
            }) => {
                if progress {
                    report_tool(&run_id, &name, &preview, exit_code);
                }
            }
            Ok(Progress::Approval { ask_id, calls }) => {
                let responder = runtime.clone();
                let id = session.clone();
                // Blocking terminal input must not delay cancellation or a deadline.
                if std::thread::Builder::new()
                    .name("exec-approval".into())
                    .spawn(move || {
                        let decisions: Vec<_> = calls
                            .iter()
                            .map(|call| ask_terminal(&call.tool, &call.target, &call.detail))
                            .collect();
                        let _ = responder.answer(&id, &ask_id, &decisions);
                    })
                    .is_err()
                {
                    let _ = runtime.cancel(&session, &run_id);
                }
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(RecvTimeoutError::Timeout) => {
                let _ = runtime.cancel(&session, &run_id);
                return Err((
                    Exit::Cancelled,
                    format!("run {run_id} did not close in time"),
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err((Exit::Turn, format!("run {run_id} ended without a result")))
            }
        }
    }
}

fn watch_signals(progress: bool) {
    let watched = ahi_unix::watch(&[
        ahi_unix::Signal::Interrupt,
        ahi_unix::Signal::Terminate,
        ahi_unix::Signal::Hangup,
    ]);
    if !watched && progress {
        eprintln!("warning: termination signals are not watched on this platform");
    }
}

fn report_tool(run_id: &str, name: &str, first: &str, exit_code: impl std::fmt::Display) {
    // The preview's first line is `<tool> <target>`, with
    // `: <reason>` after it for a denial or an error.
    let target = first
        .strip_prefix(crate::agent::MODEL_CUT_PREFIX)
        .unwrap_or(first)
        .lines()
        .next()
        .unwrap_or_default()
        .strip_prefix(name)
        .map(str::trim)
        .unwrap_or_default()
        .split(": ")
        .next()
        .unwrap_or_default();
    eprintln!("run {run_id} tool {name} {target} exit {}", exit_code);
}

fn ask_terminal(tool: &str, target: &str, detail: &str) -> bool {
    eprint!("allow {tool} {target}");
    if !detail.is_empty() {
        eprint!(" ({detail})");
    }
    eprint!("? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim(), "y" | "Y" | "yes")
}

/// The prompt from exactly one source: `-p`, `--prompt-file`, or stdin when
/// it is not a terminal. Direct tasks may omit the prompt outside `--headless`.
fn read_prompt(options: &Options, direct: bool) -> Outcome<String> {
    let default_direct = || format!("task:{}", options.task.as_deref().unwrap_or("direct"));
    let text = match (&options.prompt, &options.prompt_file) {
        (Some(_), Some(_)) => return Err(usage("give -p or --prompt-file, not both")),
        (Some(text), None) => text.clone(),
        (None, Some(path)) => {
            let metadata = std::fs::metadata(path)
                .map_err(|err| usage(format!("cannot read {}: {err}", path.display())))?;
            if !metadata.is_file() {
                return Err(usage(format!("{} is not a file", path.display())));
            }
            if metadata.len() > MAX_PROMPT_BYTES as u64 {
                return Err(usage(format!(
                    "{} is larger than the {MAX_PROMPT_BYTES} byte prompt cap",
                    path.display()
                )));
            }
            let bytes = std::fs::read(path)
                .map_err(|err| usage(format!("cannot read {}: {err}", path.display())))?;
            String::from_utf8(bytes)
                .map_err(|_| usage(format!("{} is not UTF-8 text", path.display())))?
        }
        (None, None) => {
            if options.headless {
                return Err(usage(
                    "no prompt: give -p <text>, --prompt-file <path>, or pipe text on stdin",
                ));
            }
            if std::io::stdin().is_terminal() {
                if direct {
                    return Ok(default_direct());
                }
                return Err(usage(
                    "no prompt: give -p <text>, --prompt-file <path>, or pipe text on stdin",
                ));
            }
            let mut bytes = Vec::new();
            std::io::stdin()
                .lock()
                .take(MAX_PROMPT_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|err| usage(format!("cannot read stdin: {err}")))?;
            if bytes.len() > MAX_PROMPT_BYTES {
                return Err(usage(format!(
                    "stdin is larger than the {MAX_PROMPT_BYTES} byte prompt cap"
                )));
            }
            let text = String::from_utf8(bytes).map_err(|_| usage("stdin is not UTF-8 text"))?;
            if direct && text.trim().is_empty() {
                return Ok(default_direct());
            }
            text
        }
    };
    if text.trim().is_empty() {
        return Err(usage("the prompt is empty"));
    }
    if text.len() > MAX_PROMPT_BYTES {
        return Err(usage(format!(
            "the prompt is larger than the {MAX_PROMPT_BYTES} byte cap"
        )));
    }
    Ok(text)
}

/// Whether `path` (which may not exist yet) lies inside `root`.
fn inside(path: &Path, root: &Path) -> bool {
    let resolved = match path.canonicalize() {
        Ok(resolved) => resolved,
        Err(_) => match path.parent().and_then(|parent| parent.canonicalize().ok()) {
            Some(parent) => parent.join(path.file_name().unwrap_or_default()),
            None => return false,
        },
    };
    resolved.starts_with(root)
}

/// Write `text` to a file that must not exist yet: a temporary beside it,
/// owner-only, then a rename, so a reader never sees a partial document.
fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let tmp = match parent {
        Some(parent) => parent.join(format!(
            ".{}.tmp-{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        )),
        None => PathBuf::from(format!(".result.tmp-{}", std::process::id())),
    };
    let mut file = crate::directories::private_file()
        .create_new(true)
        .open(&tmp)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if std::fs::symlink_metadata(path).is_ok() {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "the result file appeared during the run",
        ));
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exit_codes_follow_the_result_and_the_refusal_kind() {
        assert_eq!(Exit::for_result(&json!({"status": "ok"})), Exit::Ok);
        assert_eq!(
            Exit::for_result(&json!({"status": "cancelled"})),
            Exit::Cancelled
        );
        assert_eq!(
            Exit::for_result(&json!({"status": "timeout"})),
            Exit::Cancelled
        );
        assert_eq!(
            Exit::for_result(&json!({"status": "failed", "error": {"kind": "auth"}})),
            Exit::Auth
        );
        assert_eq!(
            Exit::for_result(&json!({"status": "failed", "error": {"kind": "policy"}})),
            Exit::Policy
        );
        assert_eq!(
            Exit::for_result(&json!({"status": "failed", "error": {"kind": "transport"}})),
            Exit::Turn
        );
        assert_eq!(Exit::for_kind("config").code(), 3);
        assert_eq!(Exit::for_kind("not_found").code(), 7);
        assert_eq!(Exit::for_kind("weird").code(), 1);
    }

    #[test]
    fn result_files_are_created_once_and_inside_is_lexical_after_canonical() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("exec-result");
        let path = dir.join("out/result.json");
        std::fs::create_dir(dir.join("out")).unwrap();
        write_new(&path, "{}\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
        assert_eq!(
            write_new(&path, "{}\n").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(
            std::fs::read_dir(dir.join("out")).unwrap().count() == 1,
            "no temp file left"
        );
        let root = dir.canonicalize().unwrap();
        assert!(
            inside(&dir.join("out/new.json"), &root),
            "a file that does not exist yet"
        );
        assert!(inside(&path, &root));
        assert!(!inside(Path::new("/"), &root));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
