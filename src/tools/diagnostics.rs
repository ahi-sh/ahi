use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    target: Option<String>,
}

impl Request {
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        if self.target.as_ref().is_some_and(|target| {
            target.is_empty() || target.len() > 256 || target.chars().any(char::is_control)
        }) {
            return Err("diagnostic target must contain 1 to 256 bytes of printable text");
        }
        Ok(())
    }
}

pub(super) struct Capture {
    directory: tempfile::TempDir,
}

pub(super) fn retain_logs() -> bool {
    std::env::var_os("AHI_COMMAND_DIAGNOSTIC_LOGS").as_deref() == Some(std::ffi::OsStr::new("1"))
}

impl Capture {
    pub(super) fn create(cache: &Path) -> io::Result<Self> {
        let base = cache.join("diagnostics");
        crate::directories::create_private_dir(&base)?;
        if base.symlink_metadata()?.file_type().is_symlink() {
            return Err(io::Error::other(
                "symbolic link in diagnostic log directory",
            ));
        }
        let base = base.canonicalize()?;
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.prefix("command-").tempdir_in(base)?;
        Ok(Self { directory })
    }

    pub(super) fn keep_partial(self) -> Option<Value> {
        let stdout = self.directory.path().join("stdout.log");
        let stderr = self.directory.path().join("stderr.log");
        if [&stdout, &stderr]
            .into_iter()
            .any(|path| path.metadata().is_ok_and(|m| m.len() > 0))
        {
            let _ = self.directory.keep();
            Some(
                json!({"stdout":stdout,"stderr":stderr,"complete":false,"location":"SSH client host"}),
            )
        } else {
            None
        }
    }

    pub(super) fn stream(&self, name: &str) -> io::Result<File> {
        crate::directories::private_file()
            .create_new(true)
            .open(self.directory.path().join(name))
    }
}

static SECRETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"(?i)((?:basic|bearer)\s+|--(?:user|proxy-user)=|(?:--[\w-]*(?:password|passwd|token|secret|api[-_]?key|access[-_]?key)[\w-]*\s+)|(?:[\w-]*(?:password|passwd|token|secret|api[-_]?key|access[-_]?key)[\w-]*)\s*[=:]\s*)("[^"]*"|'[^']*'|[^\s,;&]+)"#
)
    .expect("valid static regex")
});
static USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(://)([^/\s@]+)@").expect("valid static regex"));

fn sensitive_option(arg: &str) -> bool {
    let name = arg.trim_start_matches('-').to_ascii_lowercase();
    arg.starts_with('-')
        && !name.contains('=')
        && (crate::execution::environment::is_secret_env_name(&name)
            || matches!(name.as_str(), "passwd" | "user" | "u" | "proxy-user"))
}

fn redact(text: &str) -> String {
    let value = USERINFO.replace_all(text, "${1}[redacted]@");
    SECRETS.replace_all(&value, "${1}[redacted]").into_owned()
}

fn sanitize(text: &str) -> String {
    redact(text)
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect()
}

pub(super) fn redact_argv(argv: &[String]) -> Vec<String> {
    let mut hide_next = false;
    let credentials = sensitive_values(argv);
    argv.iter()
        .map(|arg| {
            if hide_next {
                hide_next = false;
                return "[redacted]".into();
            }
            hide_next = sensitive_option(arg);
            let mut value = redact(arg);
            scrub_text(&mut value, &credentials);
            value
        })
        .collect()
}

fn sensitive_values(argv: &[String]) -> Vec<String> {
    let mut values = Vec::new();
    for (i, arg) in argv.iter().enumerate() {
        if i > 0 && sensitive_option(&argv[i - 1]) {
            values.push(arg.clone());
        }
        for capture in SECRETS.captures_iter(arg) {
            values.push(capture[2].trim_matches(['\'', '"']).to_owned());
        }
        for capture in USERINFO.captures_iter(arg) {
            values.push(capture[2].to_owned());
            if let Some((_, password)) = capture[2].split_once(':') {
                values.push(password.to_owned());
            }
        }
    }
    values.retain(|s| !s.is_empty());
    values.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
    values.dedup();
    values
}

fn scrub_text(value: &mut String, credentials: &[String]) {
    if !credentials.iter().any(|secret| value.contains(secret)) {
        return;
    }
    let input = std::mem::take(value);
    let mut remaining = input.as_str();
    while !remaining.is_empty() {
        if let Some(rest) = remaining.strip_prefix("[redacted]") {
            value.push_str("[redacted]");
            remaining = rest;
        } else if let Some(rest) = credentials
            .iter()
            .find_map(|secret| remaining.strip_prefix(secret))
        {
            value.push_str("[redacted]");
            remaining = rest;
        } else if let Some(ch) = remaining.chars().next() {
            value.push(ch);
            remaining = &remaining[ch.len_utf8()..];
        } else {
            break;
        }
    }
}

fn scrub(value: &mut Value, credentials: &[String]) {
    match value {
        Value::String(value) => scrub_text(value, credentials),
        Value::Array(entries) => entries
            .iter_mut()
            .for_each(|entry| scrub(entry, credentials)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|entry| scrub(entry, credentials)),
        _ => {}
    }
}

static LOCATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(.+?):(\d+)(?::(\d+))?:\s*(?:(fatal error|error|warning|note|ERROR|Warning):\s*)?(.+)$",
    )
    .expect("valid static regex")
});
static PYTHON_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*File "([^"]+)", line (\d+)(?:, in (.+))?"#).expect("valid static regex")
});
static VERILATOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^%(Error|Warning)(?:-([\w]+))?:\s*(.+)$").expect("valid static regex")
});
static HDL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\[(\d+)\]\s*)?(FATAL|ERROR|WARNING):\s*(.+)$").expect("valid static regex")
});
static PANIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^thread '([^']+)'(?: \(\d+\))? panicked at (.+?):(\d+):(\d+):?")
        .expect("valid static regex")
});
static DARWIN_ASSERTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Assertion failed: .+, function .+, file (.+), line (\d+)\.$")
        .expect("valid static regex")
});
static POSIX_ASSERTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^.+?: (.+?):(\d+): .*Assertion .+ failed\.$").expect("valid static regex")
});
static FPGA_MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(ERROR|CRITICAL WARNING|WARNING):\s+\[([^\]]+)\]\s+(.+)$")
        .expect("valid static regex")
});
static RUST_SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:-->|:::)\s+(.+?):(\d+):(\d+)").expect("valid static regex")
});
static RUST_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(error|warning)(?:\[([^]]+)\])?:\s+(.+)$").expect("valid static regex")
});
static EMITTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[\w.-]+-)?(?:g(?:cc|\+\+)|clang(?:\+\+)?|cc|c\+\+|ld|rustc|cargo|python(?:3(?:\.\d+)?)?|pytest|iverilog|vvp|verilator|yosys|ctest)(?:-\d+)?(?:\.exe)?$")
        .expect("valid static regex")
});

fn number(text: &str) -> u64 {
    text.parse().unwrap_or(0)
}

fn location(path: &str, line: u64, column: Option<u64>) -> Value {
    json!({"path": sanitize(path), "line": line, "column": column})
}

#[derive(Serialize)]
struct Diagnostic {
    command: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    possible_emitter: Option<usize>,
    tool: String,
    severity: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    related: Vec<Value>,
}

impl Diagnostic {
    fn new(tool: &str, level: &str, message: &str) -> Self {
        Self {
            command: 0,
            possible_emitter: None,
            tool: tool.into(),
            severity: level.to_ascii_lowercase(),
            message: sanitize(message).chars().take(2048).collect(),
            primary: None,
            code: None,
            test: None,
            related: Vec::new(),
        }
    }
}

fn located(c: &Captures<'_>, tool: &str, default: &str) -> Diagnostic {
    let mut item = Diagnostic::new(tool, c.get(4).map_or(default, |s| s.as_str()), &c[5]);
    item.primary = Some(location(
        &c[1],
        number(&c[2]),
        c.get(3).map(|s| number(s.as_str())),
    ));
    item
}

fn cargo_message(value: &Value) -> Option<Diagnostic> {
    if value["reason"] != "compiler-message" {
        return None;
    }
    let message = &value["message"];
    let mut item = Diagnostic::new(
        "rustc",
        message["level"].as_str()?,
        message["message"].as_str()?,
    );
    item.code = message["code"]["code"].as_str().map(sanitize);
    for span in message["spans"].as_array()?.iter().take(24) {
        let path = span["file_name"].as_str()?;
        let location = json!({"path":sanitize(path),"line":span["line_start"],"column":span["column_start"],
            "end_line":span["line_end"],"end_column":span["column_end"],"label":span["label"].as_str().map(sanitize)});
        if span["is_primary"] == true && item.primary.is_none() {
            item.primary = Some(location);
        } else {
            item.related.push(location);
        }
    }
    for note in message["children"].as_array().into_iter().flatten().take(8) {
        if let Some(text) = note["message"].as_str() {
            item.related.push(json!({"severity":note["level"],"message":sanitize(text).chars().take(1024).collect::<String>()}));
        }
    }
    Some(item)
}

fn observed_command(line: &str) -> Option<Vec<String>> {
    let tokens = shlex::split(line)?;
    let name = Path::new(tokens.first()?).file_name()?.to_str()?;
    if tokens.len() > 128
        || !(tokens[0].starts_with("./") || (tokens.len() >= 2 && EMITTER.is_match(name)))
        || tokens
            .iter()
            .any(|s| matches!(s.as_str(), "&&" | "||" | "|" | ";" | ">" | "2>"))
    {
        return None;
    }
    Some(tokens)
}

fn scan(
    lines: &str,
    tool: &str,
    commands: &mut Vec<Vec<String>>,
    commands_bytes: &mut usize,
    findings: &mut Vec<Diagnostic>,
    omitted: &mut bool,
) {
    let mut frames = Vec::new();
    let mut panic_message = false;
    for original in lines.lines() {
        let line = original.trim();
        if std::mem::take(&mut panic_message) && !line.is_empty() && !line.starts_with("note:") {
            if let Some(panic) = findings.last_mut() {
                panic.message = sanitize(line).chars().take(2048).collect();
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if commands.len() < 32 && line.len() <= 8192 {
            if let Some(command) = observed_command(line) {
                if !commands.contains(&command) {
                    let entry_len = serde_json::to_string(&command).map_or(usize::MAX, |s| s.len());
                    if commands_bytes.saturating_add(entry_len) < 24 * 1024 {
                        *commands_bytes = commands_bytes.saturating_add(entry_len + 1);
                        commands.push(command);
                    } else {
                        *omitted = true;
                    }
                }
                continue;
            }
        }
        if let Some(frame) = PYTHON_FRAME.captures(line) {
            if frames.len() == 32 {
                frames.remove(0);
            }
            frames.push(json!({"path":sanitize(&frame[1]),"line":number(&frame[2]),"function":frame.get(3).map(|s|sanitize(s.as_str()))}));
            continue;
        }
        if let Some(span) = RUST_SPAN.captures(line) {
            if let Some(previous) = findings.last_mut() {
                let source = location(&span[1], number(&span[2]), Some(number(&span[3])));
                if previous.primary.is_none() {
                    previous.primary = Some(source);
                } else if previous.related.len() < 24 {
                    previous.related.push(source);
                }
            }
            continue;
        }
        if line.starts_with("Time:") || line.starts_with("Scope:") {
            if let Some(item) = findings.last_mut().filter(|item| item.related.len() < 24) {
                item.related.push(json!({"context":sanitize(line)}));
            }
            continue;
        }
        let item = if line.starts_with('{') {
            serde_json::from_str(line)
                .ok()
                .as_ref()
                .and_then(cargo_message)
        } else if !frames.is_empty()
            && !original.starts_with(char::is_whitespace)
            && line.split(':').next().is_some_and(|kind| {
                !kind.is_empty()
                    && kind
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
            })
        {
            let mut item = Diagnostic::new("python", "error", line);
            item.primary = frames.last().cloned();
            item.related = std::mem::take(&mut frames);
            Some(item)
        } else if let Some(failure) = line.strip_prefix("FAILED ") {
            let (test, message) = failure.split_once(" - ").unwrap_or((failure, failure));
            let mut item = Diagnostic::new("pytest", "error", message);
            item.test = Some(sanitize(test));
            let path = test.split("::").next().unwrap_or(test);
            item.primary = findings
                .iter()
                .rev()
                .filter_map(|f| f.primary.as_ref())
                .find(|p| {
                    p["path"]
                        .as_str()
                        .is_some_and(|s| s == path || Path::new(s).ends_with(path))
                })
                .cloned();
            Some(item)
        } else if let Some(c) = PANIC.captures(line) {
            let mut item = Diagnostic::new("rust", "error", line);
            item.test = Some(sanitize(&c[1]));
            item.primary = Some(location(&c[2], number(&c[3]), Some(number(&c[4]))));
            panic_message = findings.len() < 100;
            Some(item)
        } else if let Some(c) = DARWIN_ASSERTION
            .captures(line)
            .or_else(|| POSIX_ASSERTION.captures(line))
        {
            let mut item = Diagnostic::new("C/C++ runtime", "error", line);
            item.primary = Some(location(&c[1], number(&c[2]), None));
            Some(item)
        } else if let Some(c) = FPGA_MESSAGE.captures(line) {
            let mut item = Diagnostic::new(tool, &c[1], line);
            item.code = Some(sanitize(&c[2]));
            Some(item)
        } else if let Some(c) = VERILATOR.captures(line).or_else(|| HDL.captures(line)) {
            let (level, code, message) = if line.starts_with('%') {
                (&c[1], c.get(2).map(|s| sanitize(s.as_str())), &c[3])
            } else {
                (&c[2], None, &c[3])
            };
            let mut item = LOCATION.captures(message).map_or_else(
                || Diagnostic::new(tool, level, message),
                |loc| located(&loc, tool, level),
            );
            item.code = code;
            Some(item)
        } else if let Some(c) = LOCATION.captures(line) {
            let item = located(&c, tool, "error");
            if item.severity == "note" {
                if let Some(previous) = findings.last_mut().filter(|d| d.related.len() < 24) {
                    let mut note = item.primary.unwrap_or(Value::Null);
                    note["message"] = json!(item.message);
                    previous.related.push(note);
                    continue;
                }
            }
            Some(item)
        } else if let Some(c) = RUST_ERROR.captures(line) {
            let mut item = Diagnostic::new(tool, &c[1], &c[3]);
            item.code = c.get(2).map(|s| sanitize(s.as_str()));
            Some(item)
        } else if line.contains("undefined reference")
            || line.contains("referenced from:")
            || line.starts_with("Undefined symbols")
            || line.starts_with("ld: ")
            || line.starts_with("ERROR:")
            || line.contains("***Failed")
        {
            Some(Diagnostic::new(tool, "error", line))
        } else {
            None
        };
        if let Some(item) = item {
            if findings.len() < 100 {
                findings.push(item);
            } else {
                *omitted = true;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct OutputWindow {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    abbreviated: bool,
}

impl OutputWindow {
    pub(super) fn push(&mut self, data: &[u8]) {
        let half = super::run_command::MAX_STREAM_BYTES / 2;
        let head_count = data.len().min(half - self.head.len());
        self.head.extend_from_slice(&data[..head_count]);
        let rest = &data[head_count..];
        let excess = (self.tail.len() + rest.len()).saturating_sub(half);
        self.abbreviated |= excess > 0;
        self.tail.drain(..excess.min(self.tail.len()));
        self.tail.extend(&rest[rest.len().saturating_sub(half)..]);
    }

    pub(super) fn finish(mut self) -> (Vec<u8>, bool) {
        if self.abbreviated {
            join_complete_lines(&mut self.head, self.tail.make_contiguous());
        } else {
            self.head.extend(self.tail);
        }
        (self.head, self.abbreviated)
    }
}

// A partial line on either side of an omitted range can look like a valid source location.
fn join_complete_lines(head: &mut Vec<u8>, tail: &[u8]) {
    head.truncate(
        head.iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |i| i + 1),
    );
    if let Some(start) = tail.iter().position(|byte| *byte == b'\n') {
        head.extend_from_slice(&tail[start + 1..]);
    }
}

fn read_log(path: &Path) -> io::Result<(String, bool)> {
    const WINDOW: u64 = 1024 * 1024;
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut bytes = Vec::new();
    let cut = size > 2 * WINDOW;
    if cut {
        file.by_ref().take(WINDOW).read_to_end(&mut bytes)?;
        file.seek(SeekFrom::End(-(WINDOW as i64)))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        join_complete_lines(&mut bytes, &tail);
    } else {
        file.read_to_end(&mut bytes)?;
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), cut))
}

fn executable_name(argv: &[String]) -> &str {
    Path::new(&argv[0])
        .file_name()
        .and_then(|p| p.to_str())
        .unwrap_or(&argv[0])
}

pub(super) fn report(
    capture: Option<Capture>,
    request: &Request,
    argv: &[String],
    cwd: &Path,
    exit: Option<i32>,
    streams: super::run_command::CommandOutput,
) -> io::Result<String> {
    #[cfg(unix)]
    let host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    #[cfg(not(unix))]
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
    report_at(capture, request, argv, cwd, exit, streams, &host)
}

pub(super) fn report_at(
    capture: Option<Capture>,
    request: &Request,
    argv: &[String],
    cwd: &Path,
    exit: Option<i32>,
    streams: super::run_command::CommandOutput,
    execution_host: &str,
) -> io::Result<String> {
    let (out, err, mut omitted, raw) = if let Some(capture) = capture {
        let stdout = capture.directory.path().join("stdout.log");
        let stderr = capture.directory.path().join("stderr.log");
        let (out, out_cut) = read_log(&stdout)?;
        let (err, err_cut) = read_log(&stderr)?;
        let _ = capture.directory.keep();
        (
            out,
            err,
            out_cut || err_cut,
            json!({"stdout":stdout,"stderr":stderr}),
        )
    } else {
        (
            streams.stdout,
            streams.stderr,
            streams.stdout_cut || streams.stderr_cut,
            Value::Null,
        )
    };
    let tool = executable_name(argv);
    let mut commands = vec![argv.to_vec()];
    let mut commands_bytes = serde_json::to_string(&commands).map_or(0, |s| s.len());
    let mut findings = Vec::new();
    let wrapper = matches!(
        tool,
        "make" | "gmake" | "cmake" | "ninja" | "cargo" | "ctest"
    );
    let producer = if wrapper {
        "unidentified subprocess"
    } else {
        tool
    };
    scan(
        &out,
        producer,
        &mut commands,
        &mut commands_bytes,
        &mut findings,
        &mut omitted,
    );
    scan(
        &err,
        producer,
        &mut commands,
        &mut commands_bytes,
        &mut findings,
        &mut omitted,
    );
    for item in &mut findings {
        if !wrapper {
            break;
        }
        if item.tool != producer {
            continue;
        }
        let Some(path) = item.primary.as_ref().and_then(|p| p["path"].as_str()) else {
            continue;
        };
        let source = cwd.join(path);
        let mut candidates = commands.iter().enumerate().skip(1).filter(|(_, cmd)| {
            cmd.iter()
                .skip(1)
                .filter(|arg| !arg.starts_with('-'))
                .any(|arg| cwd.join(arg) == source)
        });
        if let (Some((index, _)), None) = (candidates.next(), candidates.next()) {
            item.possible_emitter = Some(index);
        }
    }
    let table: Vec<_> = commands.iter().enumerate().map(|(id,args)| json!({"id":id,"argv":redact_argv(args),"evidence":if id>0 {"printed invocation"} else if wrapper {"requested wrapper"} else {"requested invocation"}})).collect();
    let mut result = json!({"diagnostics":[],"commands":table,"execution_host":execution_host,"cwd":cwd,"selected_target":request.target.as_deref().map(sanitize),"exit_code":exit,
        "outcome":if exit == Some(0) {"success"} else {"command failed"},
        "raw_output":raw,"abbreviated":omitted});
    if findings.is_empty() && exit != Some(0) {
        let text = if err.trim().is_empty() { &out } else { &err };
        let excerpt = text
            .lines()
            .rev()
            .filter(|line| !line.trim().is_empty())
            .take(3)
            .collect::<Vec<_>>();
        result["output_excerpt"] = json!(excerpt
            .into_iter()
            .rev()
            .map(|line| sanitize(line).chars().take(512).collect::<String>())
            .collect::<Vec<_>>());
    }
    let values: Vec<_> = commands
        .iter()
        .flat_map(|args| sensitive_values(args))
        .collect();
    if !values.is_empty() {
        scrub(&mut result["selected_target"], &values);
        if let Some(excerpt) = result.get_mut("output_excerpt") {
            scrub(excerpt, &values);
        }
        if let Some(commands) = result["commands"].as_array_mut() {
            for command in commands {
                scrub(&mut command["argv"], &values);
            }
        }
    }
    let mut used = result.to_string().len();
    if used > super::search_files::MAX_OUTPUT_BYTES - 256 {
        if let Some(commands) = result["commands"].as_array_mut() {
            for command in commands {
                command["argv"] = Value::Null;
            }
        }
        result["abbreviated"] = json!(true);
        used = result.to_string().len();
    }
    let mut items = Vec::new();
    for item in findings {
        let mut value = serde_json::to_value(item)?;
        if !values.is_empty() {
            scrub(&mut value, &values);
        }
        used += value.to_string().len() + 1;
        if used > super::search_files::MAX_OUTPUT_BYTES - 256 {
            result["abbreviated"] = json!(true);
            break;
        }
        items.push(value);
    }
    result["diagnostics"] = Value::Array(items);
    if result["abbreviated"] == true && result["raw_output"].is_null() {
        result["full_output"] = json!("Set AHI_COMMAND_DIAGNOSTIC_LOGS=1 on the executing ahi process before rerunning to retain both raw streams.");
    }
    Ok(result.to_string())
}
