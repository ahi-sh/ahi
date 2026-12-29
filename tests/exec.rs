//! Local execution against a loopback provider with disposable state and workspaces.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[path = "support/fixture_directory.rs"]
mod fixture_directory;

#[path = "exec/build_context.rs"]
mod build_context;
#[path = "exec/code_search.rs"]
mod code_search;
#[cfg(unix)]
#[path = "exec/command_diagnostics.rs"]
mod command_diagnostics;
#[path = "exec/hdl_search.rs"]
mod hdl_search;
#[path = "exec/navigation_compiled.rs"]
mod navigation_compiled;
#[path = "exec/navigation_interpreted.rs"]
mod navigation_interpreted;

#[path = "exec/python_symbols.rs"]
mod python_symbols;
#[cfg(unix)]
#[path = "exec/ssh_command.rs"]
mod ssh_command;
#[path = "exec/symbol_lookup.rs"]
mod symbol_lookup;

const STREAM: &str = concat!(
    ": keepalive\r\n\r\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\r\n\r\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"世界\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":7}}\n\n",
    "data: [DONE]\n\n"
);

/// Serve one response per connection, in order, and hand back every request.
fn loopback(responses: Vec<(&str, &str, String)>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let responses: Vec<String> = responses
        .into_iter()
        .map(|(status, content_type, body)| {
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        })
        .collect();
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        responses
            .iter()
            .map(|response| serve_one(&listener, response))
            .collect()
    });
    (url, handle)
}

fn stream(body: &str) -> (&'static str, &'static str, String) {
    ("200 OK", "text/event-stream", body.to_string())
}

fn serve_one(listener: &TcpListener, response: &str) -> String {
    let (mut stream, request) = read_request(listener);
    stream.write_all(response.as_bytes()).unwrap();
    request
}

fn read_request(listener: &TcpListener) -> (std::net::TcpStream, String) {
    let deadline = Instant::now() + Duration::from_secs(45);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "no model request reached the gateway"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0, "request cut short");
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        request.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    request.push_str(std::str::from_utf8(&body).unwrap());
    (stream, request)
}

/// A Chat Completions stream requesting `calls`, then one that answers.
fn tool_round(
    calls: &[(&str, &str, serde_json::Value)],
    answer: &str,
) -> Vec<(&'static str, &'static str, String)> {
    let deltas: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            serde_json::json!({"index": index, "id": id, "type": "function",
                   "function": {"name": name, "arguments": arguments.to_string()}})
        })
        .collect();
    let first = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": deltas}}]}),
        serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
    );
    let second = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices": [{"index": 0, "delta": {"content": answer}, "finish_reason": "stop"}]})
    );
    vec![stream(&first), stream(&second)]
}

/// A fixture root: `state/` curates `local/vendor/model` at `url`, `work/`
/// is the tool root, `ops/` holds operator files beside it.
fn fixture(url: &str) -> PathBuf {
    let dir = fixture_directory::create_unique_fixture_directory("exec");
    fs::create_dir(dir.join("state")).unwrap();
    set_gateway(&dir, url);
    fs::create_dir_all(dir.join("work/src")).unwrap();
    fs::write(dir.join("work/src/a.rs"), "fn a() {}\n").unwrap();
    fs::create_dir(dir.join("ops")).unwrap();
    dir
}

fn set_gateway(dir: &Path, url: &str) {
    fs::write(
        dir.join("state/models.json"),
        format!(
            r#"{{"providers":{{"local":{{"baseUrl":"{url}","api":"openai-completions","apiKey":"gateway","models":[{{"id":"vendor/model"}}]}}}}}}"#
        ),
    )
    .unwrap();
}

fn ahi(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ahi"));
    command
        .env_remove("AHI_DELEGATE_VIA")
        .env_remove("AHI_DELEGATE_REX_SERVER")
        .arg("--state-dir")
        .arg(dir.join("state"))
        .current_dir(dir.join("work"))
        .stdin(Stdio::null());
    command
}

fn exec(dir: &Path, args: &[&str]) -> Output {
    let mut command = ahi(dir);
    command.args(["exec", "--model", "local/vendor/model"]);
    command.args(args);
    command.output().expect("ahi exec")
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

fn sessions(dir: &Path) -> Vec<serde_json::Value> {
    let listed = ahi(dir)
        .args(["session", "list", "--json"])
        .output()
        .unwrap();
    out(&listed)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_prompt_turn_prints_the_answer_and_is_recorded() {
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    let output = exec(&dir, &["-p", "say hello"]);
    assert_eq!(code(&output), 0, "{}", err(&output));
    assert_eq!(out(&output), "Hello 世界\n");
    assert_eq!(err(&output), "", "nothing on stderr without -v");
    let requests = gateway.join().unwrap();
    assert!(requests[0].contains("\"say hello\""));
    let rows = sessions(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["last_status"], "ok");
    assert_eq!(rows[0]["entries"], 4, "operator, attempt, assistant, turn");
    assert_eq!(
        rows[0]["cwd"],
        dir.join("work")
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    );

    // --format json prints the document; a second turn on the same session
    // sees the first exchange.
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    set_gateway(&dir, &url);
    let id = rows[0]["id"].as_str().unwrap();
    let output = exec(
        &dir,
        &["-p", "again", "--session", id, "--format", "json", "-v"],
    );
    assert_eq!(code(&output), 0, "{}", err(&output));
    let doc: serde_json::Value = serde_json::from_str(&out(&output)).unwrap();
    assert_eq!(doc["status"], "ok");
    assert_eq!(doc["text"], "Hello 世界");
    assert_eq!(doc["effects"], "none");
    assert_eq!(doc["origin"], "exec");
    assert_eq!(doc["session"], id);
    assert_eq!(doc["usage"]["input_tokens"], 42);
    assert_eq!(doc["input_cache"]["attempts"], 1);
    assert_eq!(doc["input_cache"]["measured_attempts"], 0);
    assert!(doc["input_cache"]["fraction"].is_null());
    assert!(doc["input_cache"]["cached_input_tokens"].is_null());
    assert!(err(&output).contains("started"), "{}", err(&output));
    let requests = gateway.join().unwrap();
    assert!(requests[0].contains("\"say hello\"") && requests[0].contains("\"again\""));
    assert_eq!(sessions(&dir)[0]["turns"], 2);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn input_cache_weights_measured_rounds_and_keeps_missing_reports_unknown() {
    let mut rounds = Vec::new();
    for id in ["first", "second", "third"] {
        let mut pair = tool_round(
            &[(id, "read_file", serde_json::json!({"path":"src/a.rs"}))],
            "done",
        );
        if id != "third" {
            pair.pop();
        }
        rounds.extend(pair);
    }
    let report = |input, cached| {
        let chunk = serde_json::json!({"choices": [], "usage":{
            "prompt_tokens": input, "completion_tokens": 1,
            "prompt_tokens_details":{"cached_tokens":cached}
        }});
        format!("data: {chunk}\n\n")
    };
    for (round, usage) in rounds.iter_mut().zip([
        report(5, 4) + &report(10, 0),
        String::new(),
        report(20, 30),
        report(90, 80),
    ]) {
        round.2 = round.2.replace("data: [DONE]", &(usage + "data: [DONE]"));
    }
    let (url, gateway) = loopback(rounds);
    let dir = fixture(&url);
    fs::write(dir.join("work/ahi.tools.yaml"), "version: 1\nrules:\n- {id: src, action: tool_call, match: {tool: read_file, path: src}, effect: approve}\n").unwrap();
    let output = exec(&dir, &["-p", "read", "--format", "json"]);
    assert!(output.status.success(), "{}", err(&output));
    assert_eq!(gateway.join().unwrap().len(), 4);
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["usage"]["input_tokens"], 90);
    assert_eq!(
        doc["input_cache"],
        serde_json::json!({
            "attempts":4, "measured_attempts":2, "input_tokens":100,
            "cached_input_tokens":80, "fraction":0.8
        })
    );
    let shown = ahi(&dir)
        .args(["session", "show", doc["session"].as_str().unwrap()])
        .output()
        .unwrap();
    assert!(out(&shown).contains("input cache 80/100 tokens (80.0%), 2/4 attempts measured"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn headless_takes_files_outside_the_workdir_and_writes_the_document_once() {
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    let prompt = dir.join("ops/task.md");
    fs::write(&prompt, "do the thing\n").unwrap();
    let result = dir.join("ops/result.json");
    let bad = exec(
        &dir,
        &[
            "--headless",
            "-p",
            "x",
            "--result-file",
            result.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&bad), 2);
    assert!(err(&bad).contains("--prompt-file"));
    let no_result = exec(
        &dir,
        &["--headless", "--prompt-file", prompt.to_str().unwrap()],
    );
    assert_eq!(code(&no_result), 2);
    fs::write(dir.join("work/inside.md"), "x").unwrap();
    let inside = exec(
        &dir,
        &[
            "--headless",
            "--prompt-file",
            dir.join("work/inside.md").to_str().unwrap(),
            "--result-file",
            result.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&inside), 2);
    assert!(err(&inside).contains("inside the working directory"));
    let mismatch = exec(
        &dir,
        &[
            "--headless",
            "--prompt-file",
            prompt.to_str().unwrap(),
            "--result-file",
            result.to_str().unwrap(),
            "--prompt-sha256",
            "00",
        ],
    );
    assert_eq!(code(&mismatch), 2);
    assert!(!result.exists(), "no document for a refused run");
    assert!(
        sessions(&dir).is_empty(),
        "nothing recorded for refused runs"
    );

    let digest = {
        use sha2::Digest;
        sha2::Sha256::digest(b"do the thing\n")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let output = exec(
        &dir,
        &[
            "--headless",
            "--prompt-file",
            prompt.to_str().unwrap(),
            "--result-file",
            result.to_str().unwrap(),
            "--prompt-sha256",
            &digest,
            "--run-id",
            "task-1",
        ],
    );
    assert_eq!(code(&output), 0, "{}", err(&output));
    assert_eq!(out(&output), "Hello 世界\n");
    assert!(err(&output).contains("run task-1"), "{}", err(&output));
    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&result).unwrap()).unwrap();
    assert_eq!(doc["run_id"], "task-1");
    assert_eq!(doc["status"], "ok");
    assert_eq!(doc["prompt_sha256"], digest);
    assert_eq!(doc["tools"]["calls"], 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&result).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    gateway.join().unwrap();

    // The same run id again is answered from the record, no gateway needed;
    // the result file is refused because it exists.
    let existing = exec(
        &dir,
        &[
            "--headless",
            "--prompt-file",
            prompt.to_str().unwrap(),
            "--result-file",
            result.to_str().unwrap(),
            "--run-id",
            "task-1",
        ],
    );
    assert_eq!(code(&existing), 2);
    assert!(err(&existing).contains("already exists"));
    let id = sessions(&dir)[0]["id"].as_str().unwrap().to_string();
    let replayed = exec(
        &dir,
        &[
            "-p",
            "do the thing\n",
            "--run-id",
            "task-1",
            "--session",
            &id,
            "--format",
            "json",
            "-v",
        ],
    );
    assert_eq!(code(&replayed), 0, "{}", err(&replayed));
    let doc: serde_json::Value = serde_json::from_str(&out(&replayed)).unwrap();
    assert_eq!(doc["text"], "Hello 世界");
    assert!(err(&replayed).contains("from the record"));
    let changed = exec(
        &dir,
        &[
            "-p",
            "something else",
            "--run-id",
            "task-1",
            "--session",
            &id,
        ],
    );
    assert_eq!(code(&changed), 7, "{}", err(&changed));
    assert!(err(&changed).contains("different prompt"));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_child_exit_is_not_a_successful_command_or_a_policy_denial() {
    for code in [7, 126] {
        let (url, gateway) = loopback(tool_round(
            &[(
                "cmd",
                "run_command",
                serde_json::json!({"argv":["sh","-c",format!("printf fixture-diagnostic >&2; exit {code}")]}),
            )],
            "diagnosed",
        ));
        let dir = fixture(&url);
        fs::write(dir.join("work/ahi.tools.yaml"), "version: 1\nrules:\n  - {id: command, action: command, match: {argv: [sh, -c]}, effect: approve}\n").unwrap();
        let output = exec(&dir, &["-p", "run fixture", "-v", "--format", "json"]);
        assert!(output.status.success(), "{}", err(&output)); // model handled the tool failure
        assert!(err(&output).contains(&format!("tool run_command . exit {code}")));
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(doc["tools"]["errors"], 1);
        assert_eq!(doc["tools"]["denied"], 0);
        assert_eq!(doc["ledger"][0]["exit_code"], code);
        let calls = gateway.join().unwrap();
        let wire: serde_json::Value =
            serde_json::from_str(calls[1].split_once("\r\n\r\n").unwrap().1).unwrap();
        let result = wire["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(result["tool_call_id"], "cmd");
        assert_eq!(
            result["content"],
            format!("exit {code}\n--- stderr\nfixture-diagnostic")
        );
        let shown = ahi(&dir)
            .args(["session", "show", doc["session"].as_str().unwrap()])
            .output()
            .unwrap();
        assert!(out(&shown).contains(&format!("[tool exit {code}]")));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn tools_run_under_policy_and_an_ask_is_denied_headless() {
    let (url, gateway) = loopback(tool_round(
        &[
            ("c1", "read_file", serde_json::json!({"path": "src/a.rs"})),
            (
                "c2",
                "write_file",
                serde_json::json!({"path": "src/new.rs", "content": "// new\n"}),
            ),
            ("c3", "run_command", serde_json::json!({"argv": ["true"]})),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let policy = dir.join("ops/task.tools.yaml");
    fs::write(
        &policy,
        "version: 1\nrules:\n\
         - {id: reads, action: tool_call, match: {tool: read_file, path: src}, effect: approve}\n\
         - {id: writes, action: file_write, match: {tool: write_file, path: src}, effect: approve, ask: true}\n\
         - {id: noop, action: command, match: {argv: ['true']}, effect: approve}\n",
    )
    .unwrap();
    let prompt = dir.join("ops/task.md");
    fs::write(&prompt, "read and write").unwrap();
    let result = dir.join("ops/result.json");
    let output = exec(
        &dir,
        &[
            "--headless",
            "--prompt-file",
            prompt.to_str().unwrap(),
            "--result-file",
            result.to_str().unwrap(),
            "--tools",
            policy.to_str().unwrap(),
            "--run-id",
            "tools-1",
        ],
    );
    assert_eq!(code(&output), 0, "{}", err(&output));
    assert_eq!(out(&output), "done\n");
    let progress = err(&output);
    assert!(
        progress.contains("tool read_file src/a.rs exit 0"),
        "{progress}"
    );
    assert!(
        progress.contains("tool write_file src/new.rs exit 126"),
        "{progress}"
    );
    assert!(progress.contains("tool run_command . exit 0"), "{progress}");
    assert!(!progress.contains("// new"), "no file contents on stderr");
    assert!(!dir.join("work/src/new.rs").exists(), "the ask was denied");
    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&result).unwrap()).unwrap();
    assert_eq!(doc["tools"]["calls"], 3);
    assert_eq!(doc["tools"]["ask_denied"], 1);
    assert_eq!(doc["tools"]["denied"], 1);
    assert_eq!(doc["effects"], "some");
    let ledger = doc["ledger"].as_array().unwrap();
    assert_eq!(ledger.len(), 1, "{ledger:?}");
    assert_eq!(ledger[0]["tool"], "run_command");
    assert_eq!(ledger[0]["ran"], true);
    let requests = gateway.join().unwrap();
    assert!(
        requests[1].contains("no operator is attending"),
        "the model is told why: {}",
        requests[1]
    );
    let audit = fs::read_to_string(dir.join("state/audit.log")).unwrap();
    let line: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(line["origin"], "exec");
    assert_eq!(line["run_id"], "tools-1");

    // A policy file inside the workdir, and a bad one, are refused.
    let inside = dir.join("work/p.yaml");
    fs::write(&inside, "version: 1\nrules: []\n").unwrap();
    let refused = exec(&dir, &["-p", "x", "--tools", inside.to_str().unwrap()]);
    assert_eq!(code(&refused), 2);
    fs::write(&policy, "nope: [").unwrap();
    let invalid = exec(&dir, &["-p", "x", "--tools", policy.to_str().unwrap()]);
    assert_eq!(code(&invalid), 5, "{}", err(&invalid));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_timeout_closes_the_turn_as_timeout_with_exit_6_and_check_validates() {
    // A gateway that accepts and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let silent = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_secs(4));
        drop(stream);
    });
    let dir = fixture(&url);
    let result = dir.join("ops/result.json");
    let started = Instant::now();
    let output = exec(
        &dir,
        &[
            "-p",
            "slow",
            "--timeout",
            "1",
            "--result-file",
            result.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&output), 6, "{}", err(&output));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(out(&output).trim(), "", "nothing on stdout for text");
    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&result).unwrap()).unwrap();
    assert_eq!(doc["status"], "timeout");
    assert_eq!(doc["effects"], "none");
    assert_eq!(sessions(&dir)[0]["last_status"], "timeout");
    silent.join().unwrap();

    let ok = exec(&dir, &["--check", "-p", "ignored"]);
    assert_eq!(code(&ok), 0, "{}", err(&ok));
    assert!(err(&ok).contains("ok:"));
    let unknown = ahi(&dir)
        .args(["exec", "--model", "local/other", "--check"])
        .output()
        .unwrap();
    assert_eq!(code(&unknown), 3, "{}", err(&unknown));
    let no_prompt = exec(&dir, &[]);
    assert_eq!(code(&no_prompt), 2);
    assert!(
        err(&no_prompt).contains("prompt is empty"),
        "{}",
        err(&no_prompt)
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retired_commands_and_routes_fail_before_session_creation() {
    let dir = fixture("http://127.0.0.1:1/v1");
    for arguments in [
        &["serve", "--help"][..],
        &["serve", "start"],
        &["serve", "stop"],
        &["serve", "version"],
        &["connect"],
        &["version", "protocol"],
        &["tui", "--socket", "retired.sock"],
        &["tui", "--via", "retired-connector"],
        &["tui", "--standalone"],
        &[
            "exec",
            "--model",
            "local/vendor/model",
            "-p",
            "hello",
            "--socket",
            "retired.sock",
        ],
        &[
            "exec",
            "--model",
            "local/vendor/model",
            "-p",
            "hello",
            "--via",
            "retired-connector",
        ],
        &[
            "exec",
            "--model",
            "local/vendor/model",
            "-p",
            "hello",
            "--standalone",
        ],
    ] {
        let output = ahi(&dir).args(arguments).output().unwrap();
        assert_eq!(code(&output), 2, "{arguments:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
    }
    assert!(!dir.join("state/sessions").exists());
    assert!(!dir.join("state/run").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_interrupted_request_remains_pending_after_writer_handoff() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = fixture(&format!("http://{}/v1", listener.local_addr().unwrap()));
    let mut writer = ahi(&dir)
        .args([
            "exec",
            "--model",
            "local/vendor/model",
            "--run-id",
            "pending",
            "-p",
            "review",
            "--timeout",
            "15",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (_connection, request) = read_request(&listener);
    assert!(request.contains("review"));
    let rows = sessions(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["turns"], 0);
    let id = rows[0]["id"].as_str().unwrap();
    let path = dir.join("state/sessions").join(format!("{id}.jsonl"));
    let before = fs::read(&path).unwrap();
    let repeated = [
        "--session",
        id,
        "--run-id",
        "pending",
        "-p",
        "review",
        "--timeout",
        "15",
        "--format",
        "json",
    ];
    let contender = exec(&dir, &repeated);
    writer.kill().unwrap();
    writer.wait().unwrap();
    assert_eq!(code(&contender), 7, "{contender:?}");
    assert!(err(&contender).contains("held"));

    let reopened = exec(&dir, &repeated);
    assert_eq!(code(&reopened), 7, "{reopened:?}");
    let result: serde_json::Value = serde_json::from_slice(&reopened.stdout).unwrap();
    assert_eq!(result["run_id"], "pending");
    assert_eq!(result["status"], "failed");
    assert_eq!(result["effects"], "unknown");
    assert_eq!(result["error"]["kind"], "session");
    let another = exec(
        &dir,
        &[
            "--session",
            id,
            "--run-id",
            "next",
            "-p",
            "continue",
            "--timeout",
            "2",
        ],
    );
    assert_eq!(code(&another), 7);
    assert!(err(&another).contains("pending"));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    fs::remove_dir_all(dir).unwrap();
}

fn request_body(request: &str) -> serde_json::Value {
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn local_task(task: Option<&str>) -> serde_json::Value {
    let mut arguments =
        serde_json::json!({"local_profile":"workspace","prompt":"summarize the source"});
    if let Some(task) = task {
        arguments["task"] = task.into();
    }
    arguments
}

fn delegate_task(
    dir: &Path,
    parent: Option<&str>,
    task: Option<&str>,
    approved: bool,
) -> (serde_json::Value, Vec<serde_json::Value>) {
    let mut turns = tool_round(
        &[("assign", "delegate", local_task(task))],
        "delegated and done",
    );
    turns.splice(
        1..1,
        tool_round(
            &[("read", "read_file", serde_json::json!({"path":"src/a.rs"}))],
            "child answer",
        ),
    );
    let (url, gateway) = loopback(turns);
    set_gateway(dir, &url);
    let policy = dir.join("ops/tools.yaml");
    let effect = if approved { "approve" } else { "deny" };
    fs::write(&policy, format!(
        "version: 1\nrules:\n\
        - {{id: work, action: delegate, match: {{local_profile: workspace}}, effect: approve}}\n\
        - {{id: source, action: tool_call, match: {{tool: read_file, path: src/a.rs}}, effect: {effect}}}\n\
        - {{id: list, action: tool_call, match: {{tool: list_dir}}, effect: approve}}\n"
    )).unwrap();
    let mut arguments = vec![
        "exec",
        "--model",
        "local/vendor/model",
        "--format",
        "json",
        "--tools",
        policy.to_str().unwrap(),
        "-p",
        "request a summary",
    ];
    if let Some(id) = parent {
        arguments.extend(["--session", id]);
    }
    let output = ahi(dir).args(arguments).output().unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["status"], "ok");
    assert_eq!(document["effects"], "none");
    assert_eq!(document["tools"]["calls"], 1);
    assert_eq!(document["ledger"][0]["tool"], "delegate");
    assert_eq!(document["ledger"][0]["worker"], "local:workspace");
    assert_eq!(document["ledger"][0]["status"], "ok");
    let requests: Vec<_> = gateway
        .join()
        .unwrap()
        .iter()
        .map(|wire| request_body(wire))
        .collect();
    assert!(requests[1]["messages"]
        .to_string()
        .contains("summarize the source"));
    assert!(requests[1]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|tool| tool["function"]["name"] != "delegate"));
    let parent_result = requests[3]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(parent_result["tool_call_id"], "assign");
    assert!(parent_result["content"]
        .as_str()
        .unwrap()
        .contains("child answer"));
    assert!(parent_result["content"]
        .as_str()
        .unwrap()
        .contains("effects: none"));
    (document, requests)
}

#[test]
fn a_local_child_reopens_under_the_current_parent_policy() {
    let dir = fixture("http://127.0.0.1:1/v1");
    let (first, requests) = delegate_task(&dir, None, None, true);
    let parent = first["session"].as_str().unwrap();
    let child = first["ledger"][0]["session"].as_str().unwrap();
    assert_ne!(parent, child);
    let read = requests[2]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(read["tool_call_id"], "read");
    assert!(read["content"].as_str().unwrap().contains("fn a()"));
    fs::write(dir.join("work/src/a.rs"), "private after revocation").unwrap();
    let (second, requests) = delegate_task(&dir, Some(parent), Some(child), false);
    assert_eq!(second["ledger"][0]["session"], child);
    let read = requests[2]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(read["tool_call_id"], "read");
    assert!(read["content"].as_str().unwrap().contains("denied"));
    assert!(!requests[2].to_string().contains("private after revocation"));
    assert!(requests[1]["messages"].to_string().contains("child answer"));
    let rows = sessions(&dir);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["turns"] == 2));
    let audit = fs::read_to_string(dir.join("state/audit.log")).unwrap();
    assert!(audit.contains("\"tool\":\"delegate\""));
    assert!(!audit.contains("summarize the source"));

    let path = dir.join("state/sessions").join(format!("{child}.jsonl"));
    let before = fs::read(&path).unwrap();
    let direct = exec(&dir, &["--session", child, "-p", "independent turn"]);
    assert_eq!(code(&direct), 7, "{direct:?}");
    assert!(err(&direct).contains("through its parent"));

    let (url, gateway) = loopback(tool_round(
        &[("assign", "delegate", local_task(Some(child)))],
        "refused",
    ));
    set_gateway(&dir, &url);
    let unrelated = ahi(&dir)
        .args([
            "exec",
            "--model",
            "local/vendor/model",
            "-p",
            "try another parent",
            "--tools",
        ])
        .arg(dir.join("ops/tools.yaml"))
        .output()
        .unwrap();
    assert_eq!(code(&unrelated), 0, "{unrelated:?}");
    let requests = gateway.join().unwrap();
    assert!(requests[1].contains("does not belong to this parent session"));
    assert_eq!(fs::read(path).unwrap(), before);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_delegation_cannot_create_a_local_worker() {
    let dir = fixture("http://127.0.0.1:1/v1");
    let policy = dir.join("ops/tools.yaml");

    let arguments = [
        "--tools",
        policy.to_str().unwrap(),
        "-p",
        "request a summary",
    ];
    for selector in ["worker: docs", "local_profile: rex-scratch"] {
        let legacy = format!(
            "version: 1\nrules:\n- {{id: legacy, action: delegate, match: {{{selector}}}, effect: approve}}\n"
        );
        fs::write(&policy, legacy).unwrap();
        let rejected = exec(&dir, &arguments);
        assert_eq!(code(&rejected), 5, "{selector}: {rejected:?}");
        assert!(sessions(&dir).is_empty());
    }

    let local = "version: 1\nrules:\n- {id: work, action: delegate, match: {local_profile: workspace}, effect: approve}\n";
    fs::write(&policy, local).unwrap();
    for variable in ["AHI_DELEGATE_VIA", "AHI_DELEGATE_REX_SERVER"] {
        let (url, gateway) = loopback(tool_round(
            &[("assign", "delegate", local_task(None))],
            "refused",
        ));
        set_gateway(&dir, &url);
        let output = ahi(&dir)
            .env(variable, "retired-connector")
            .args(["exec", "--model", "local/vendor/model"])
            .args(arguments)
            .output()
            .unwrap();
        assert_eq!(code(&output), 0, "{output:?}");
        let requests = gateway.join().unwrap();
        assert!(requests[1].contains(&format!("{variable} is incompatible with local delegation")));
    }
    assert_eq!(sessions(&dir).len(), 2);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn skill_command_wildcards_execute_only_real_bundled_scripts() {
    use serde_json::json;
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (url, gateway) = loopback(tool_round(
        &[
            (
                "r",
                "run_command",
                json!({"skill":"repo/check", "script":"scripts/sub/check", "args":["two words"]}),
            ),
            (
                "o",
                "run_command",
                json!({"skill":"operator/check", "script":"scripts/sub/check"}),
            ),
            (
                "link",
                "run_command",
                json!({"skill":"repo/check", "script":"scripts/link"}),
            ),
            (
                "escape",
                "run_command",
                json!({"skill":"repo/check", "script":"scripts/../../other"}),
            ),
            (
                "raw",
                "run_command",
                json!({"argv":["sh", "-c", "echo should-not-run"]}),
            ),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let home = dir.join("home");
    for (root, marker) in [(dir.join("work"), "repo"), (home.clone(), "operator")] {
        let skill = root.join(".agents/skills/check");
        fs::create_dir_all(skill.join("scripts/sub")).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: check\ndescription: Fixture\n---\nInstructions",
        )
        .unwrap();
        let script = skill.join("scripts/sub/check");
        fs::write(
            &script,
            format!("#!/bin/sh\n[ -d src ] || exit 9\nprintf 'ran-{marker}:%s' \"$1\"\n"),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(script, skill.join("scripts/link")).unwrap();
    }
    let policy = dir.join("ops/scripts.yaml");
    fs::write(&policy, "version: 1\nrules:\n- {id: r, action: skill_command, match: {skill: 'repo/*', script: 'scripts/**'}, effect: approve}\n- {id: o, action: skill_command, match: {skill: 'operator/*', script: 'scripts/**'}, effect: approve}\n").unwrap();
    let output = ahi(&dir)
        .env("HOME", &home)
        .args([
            "exec",
            "--model",
            "local/vendor/model",
            "-p",
            "run the checks",
            "--tools",
        ])
        .arg(policy)
        .output()
        .unwrap();
    assert_eq!(code(&output), 0, "{}", err(&output));
    let requests = gateway.join().unwrap();
    let body: serde_json::Value =
        serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let replies: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert!(replies[0].contains("ran-repo:two words"), "{replies:?}");
    assert!(replies[1].contains("ran-operator:"));
    assert!(replies[2].contains("not a regular, non-symlink file"));
    assert!(replies[3].contains("relative file below scripts/"));
    assert!(replies[4].contains("denied"));
    let file = fs::read_dir(dir.join("state/sessions"))
        .unwrap()
        .map(Result::unwrap)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let entries: Vec<serde_json::Value> = fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let started: Vec<_> = entries
        .iter()
        .filter(|e| e["type"] == "command_started")
        .map(|e| e["call_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        started,
        ["r", "o"],
        "denied and unspawnable targets must not report a start"
    );
    for id in started {
        let start = entries
            .iter()
            .position(|e| e["type"] == "command_started" && e["call_id"] == id)
            .unwrap();
        let end = entries
            .iter()
            .position(|e| e["result"]["call_id"] == id)
            .unwrap();
        assert!(start < end);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn headless_explicit_skill_loads_before_inference_and_reads_nested_support() {
    let (url, gateway) = loopback(tool_round(
        &[(
            "nested",
            "load_skill",
            serde_json::json!({"name": "operator/review", "file": "references/guide.md"}),
        )],
        "review complete",
    ));
    let dir = fixture(&url);
    let home = dir.join("home");
    for (root, body) in [
        (dir.join("work"), "REPOSITORY INSTRUCTIONS\n"),
        (home.clone(), "OPERATOR INSTRUCTIONS\n"),
    ] {
        let skill = root.join(".agents/skills/review");
        fs::create_dir_all(skill.join("references")).unwrap();
        fs::write(skill.join("SKILL.md"), format!("---\nname: review\ndescription: Review changes\nlicense: MIT\nmetadata: {{author: fixture}}\nallowed-tools: 'Bash(*)'\ndisable-model-invocation: true\n---\n{body}")).unwrap();
        fs::write(skill.join("references/guide.md"), "NESTED GUIDE\n").unwrap();
    }
    let policy = dir.join("ops/skills.yaml");
    fs::write(&policy, "version: 1\nrules:\n- {id: review, action: skill, match: {skill: 'operator/*'}, effect: approve}\n").unwrap();
    let prompt = dir.join("ops/prompt.txt");
    fs::write(&prompt, "Before $review and\n$review after").unwrap();
    let result = dir.join("ops/result.json");
    let output = ahi(&dir)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .args([
            "exec",
            "--model",
            "local/vendor/model",
            "--headless",
            "--run-id",
            "scoped-review",
            "--skill",
            "operator/review",
            "--skill",
            "operator/review",
            "--prompt-file",
        ])
        .arg(&prompt)
        .arg("--result-file")
        .arg(&result)
        .arg("--tools")
        .arg(&policy)
        .output()
        .unwrap();
    assert_eq!(code(&output), 0, "{}", err(&output));
    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(result).unwrap()).unwrap();
    assert_eq!(doc["text"], "review complete");
    assert_eq!(doc["tools"]["skills"], 2);
    assert_eq!(doc["ledger"][0]["root"], "operator");
    assert_eq!(doc["ledger"][1]["file"], "references/guide.md");
    let requests = gateway.join().unwrap();
    assert_eq!(requests.len(), 2);
    let first: serde_json::Value =
        serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        first["messages"][1]["content"],
        "Before $review and\n$review after"
    );
    assert!(requests[0].contains("OPERATOR INSTRUCTIONS"));
    assert!(!requests[0].contains("REPOSITORY INSTRUCTIONS"));
    assert!(!requests[0].contains("Bash(*)"));
    assert_eq!(first["tools"].as_array().unwrap().len(), 1);
    assert_eq!(first["tools"][0]["function"]["name"], "load_skill");
    assert!(requests[1].contains("NESTED GUIDE"));
    let audit = fs::read_to_string(dir.join("state/audit.log")).unwrap();
    assert_eq!(audit.lines().count(), 2);
    assert!(!audit.contains("OPERATOR INSTRUCTIONS"));
    assert_eq!(
        doc["requested_skills"],
        serde_json::json!(["operator/review", "operator/review"])
    );
    let replay = |scope| {
        exec(
            &dir,
            &[
                "--session",
                doc["session"].as_str().unwrap(),
                "--run-id",
                "scoped-review",
                "--skill",
                scope,
                "--skill",
                scope,
                "-p",
                "Before $review and\n$review after",
            ],
        )
    };
    let same = replay("operator/review");
    assert_eq!(code(&same), 0, "{}", err(&same));
    assert_eq!(out(&same).trim(), "review complete");
    let different = replay("repo/review");
    assert_eq!(code(&different), 7, "{}", err(&different));
    assert!(err(&different).contains("different skill selections"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn headless_explicit_skill_requiring_approval_stops_before_inference() {
    let (url, gateway) = loopback(vec![]);
    let dir = fixture(&url);
    let skill = dir.join("work/.agents/skills/review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: review\ndescription: Review\n---\nPRIVATE INSTRUCTIONS\n",
    )
    .unwrap();
    let policy = dir.join("ops/skills.yaml");
    fs::write(&policy, "version: 1\nrules:\n- {id: review, action: skill, match: {skill: repo/review}, effect: approve, ask: true}\n").unwrap();
    let prompt = dir.join("ops/prompt.txt");
    let result = dir.join("ops/result.json");
    fs::write(&prompt, "Please $review now").unwrap();
    let output = exec(
        &dir,
        &[
            "--headless",
            "--skill",
            "repo/review",
            "--prompt-file",
            prompt.to_str().unwrap(),
            "--result-file",
            result.to_str().unwrap(),
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&output), 5, "{}", err(&output));
    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(result).unwrap()).unwrap();
    assert_eq!(doc["tools"]["ask_denied"], 1);
    assert_eq!(doc["error"]["kind"], "policy");
    assert!(doc["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no model request was sent"));
    assert!(!out(&output).contains("PRIVATE INSTRUCTIONS"));
    assert!(gateway.join().unwrap().is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_skill_load_is_in_the_result_the_session_and_the_audit_log() {
    let (url, gateway) = loopback(tool_round(
        &[(
            "c1",
            "load_skill",
            serde_json::json!({"name": "repo/rust-review"}),
        )],
        "reviewed",
    ));
    let dir = fixture(&url);
    let skill = dir.join("work/.agents/skills/rust-review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: rust-review\ndescription: Review Rust changes\n---\n# Review\nLook twice.\n",
    )
    .unwrap();
    let policy = dir.join("ops/skills.tools.yaml");
    fs::write(
        &policy,
        "version: 1\nrules:\n\
         - {id: review, action: skill, match: {skill: repo/rust-review}, effect: approve}\n",
    )
    .unwrap();
    let output = exec(
        &dir,
        &[
            "-p",
            "review it",
            "--tools",
            policy.to_str().unwrap(),
            "--run-id",
            "skill-1",
            "--format",
            "json",
        ],
    );
    assert_eq!(code(&output), 0, "{}", err(&output));
    let doc: serde_json::Value = serde_json::from_str(&out(&output)).unwrap();
    assert_eq!(doc["text"], "reviewed");
    assert_eq!(doc["tools"]["calls"], 1);
    assert_eq!(doc["tools"]["skills"], 1);
    assert_eq!(doc["effects"], "none");
    let record = &doc["ledger"][0];
    assert_eq!(record["tool"], "load_skill");
    assert_eq!(record["name"], "repo/rust-review");
    assert_eq!(record["root"], "repo");
    assert_eq!(record["bytes"], 21);
    assert_eq!(record["sha256"].as_str().unwrap().len(), 64);
    assert!(record.get("text").is_none(), "{record}");
    let requests = gateway.join().unwrap();
    assert!(
        requests[0].contains("rust-review: Review Rust changes"),
        "the description is advertised: {}",
        requests[0]
    );
    assert!(
        requests[1].contains("Look twice."),
        "the text reaches the model as a tool result: {}",
        requests[1]
    );
    let audit = fs::read_to_string(dir.join("state/audit.log")).unwrap();
    let line: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(line["tool"], "load_skill");
    assert_eq!(line["name"], "repo/rust-review");
    assert_eq!(line["root"], "repo");
    assert_eq!(line["run_id"], "skill-1");
    assert!(line.get("text").is_none());
    let rows = sessions(&dir);
    let id = rows[0]["id"].as_str().unwrap();
    let shown = ahi(&dir).args(["session", "show", id]).output().unwrap();
    assert_eq!(code(&shown), 0, "{}", err(&shown));
    assert!(
        out(&shown).contains("— skill repo/rust-review (repo, 21 bytes)"),
        "{}",
        out(&shown)
    );
    assert!(
        !out(&shown).contains("Look twice"),
        "show never prints the text"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_profile_overrides_binding_and_is_part_of_retry_identity() {
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    let check = |name: &str| exec(&dir, &["--check", "--profile", name]);
    assert_eq!(code(&check("invalid name")), 2);
    assert_eq!(code(&check("quick")), 3);
    fs::write(dir.join("state/profiles.json"), r#"{
        "version":2,
        "profiles":{"quick":{"model":"Follow decisive branches.","sampling":{"top_k":4}},"usual":{"task":"Review every branch."}},
        "overrides":[{"gateway":"local","model":"vendor/model","origin":"exec","profile":"usual"}]
    }"#).unwrap();
    assert_eq!(code(&check("unknown")), 3);
    assert_eq!(code(&check("quick")), 0);
    assert_eq!(
        code(&exec(
            &dir,
            &["--check", "--profile", "quick", "--task", "build"]
        )),
        3
    );
    let args = ["-p", "inspect", "--run-id", "named", "--format", "json"];
    let run = exec(&dir, &[&args[..], &["--profile", "quick"]].concat());
    assert_eq!(code(&run), 0, "{}", err(&run));
    let doc: serde_json::Value = serde_json::from_str(&out(&run)).unwrap();
    assert_eq!(doc["requested_profile"], "quick");
    assert!(doc.get("requested_task").is_none());
    let requests = gateway.join().unwrap();
    assert!(requests[0].contains("Follow decisive branches."));
    assert!(!requests[0].contains("Review every branch."));
    assert_eq!(request_body(&requests[0])["top_k"], 4);
    let session = sessions(&dir)[0]["id"].as_str().unwrap().to_string();
    let retry = |flags: &[&str]| exec(&dir, &[&args[..], &["--session", &session], flags].concat());
    assert_eq!(code(&retry(&["--profile", "quick"])), 0);
    for flags in [&["--profile", "usual"][..], &[]] {
        let conflict = retry(flags);
        assert_eq!(code(&conflict), 7, "{}", err(&conflict));
        assert!(err(&conflict).contains("different profile"));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_task_selects_guidance_and_is_part_of_retry_identity() {
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    let check = |label: &str| exec(&dir, &["--check", "--task", label]);
    assert_eq!(code(&check("invalid label")), 2);
    assert_eq!(code(&check("capacity")), 3);
    fs::write(dir.join("state/profiles.json"), r#"{
        "version":2,
        "profiles":{"base":{"task":"Check units.","sampling":{"top_k":5}},"net":{"task":"Compare utilization fractions.","sampling":{"top_k":7}},"code":{"task":"Trace the branch."}},
        "tasks":{
            "capacity":{"profile":"net","guidance":"Compare utilization fractions."},
            "build":{"profile":"code"}
        }
    }"#).unwrap();
    assert_eq!(code(&check("unknown")), 3);
    assert_eq!(code(&check("capacity")), 0);
    let args = [
        "-p",
        "inspect",
        "--run-id",
        "routed",
        "--format",
        "json",
        "--profile",
        "base",
    ];
    let run = exec(&dir, &[&args[..], &["--task", "capacity"]].concat());
    assert_eq!(code(&run), 0, "{}", err(&run));
    let doc: serde_json::Value = serde_json::from_str(&out(&run)).unwrap();
    assert_eq!(doc["requested_task"], "capacity");
    let requests = gateway.join().unwrap();
    assert_eq!(doc["requested_profile"], "base");
    assert_eq!(request_body(&requests[0])["top_k"], 5);
    assert!(requests[0].contains(r"Check units.\nCompare utilization fractions."));
    assert!(!requests[0].contains("Trace the branch."));
    let session = sessions(&dir)[0]["id"].as_str().unwrap().to_string();
    let retry = |label: &str| {
        exec(
            &dir,
            &[&args[..], &["--session", &session, "--task", label]].concat(),
        )
    };
    assert_eq!(code(&retry("capacity")), 0);
    let conflict = retry("build");
    assert_eq!(code(&conflict), 7, "{}", err(&conflict));
    assert!(err(&conflict).contains("different task"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_reads_are_authorized_recorded_and_checked_on_retry() {
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    fs::write(dir.join("work/src/b.rs"), "fn b() {}\n").unwrap();
    fs::write(dir.join("work/private.txt"), "hidden-marker").unwrap();
    let policy = dir.join("ops/read.yaml");
    fs::write(&policy, "version: 1\ndefault: deny\nrules:\n- {id: src, action: tool_call, match: {tool: read_file, path: src}, effect: approve}\n").unwrap();
    let args = [
        "-p",
        "inspect",
        "--format",
        "json",
        "--tools",
        policy.to_str().unwrap(),
    ];
    let read = |extra: &[&str]| exec(&dir, &[&args[..], extra].concat());
    assert_eq!(code(&read(&["--read", "../private.txt"])), 2);
    let denied = read(&["--read", "private.txt"]);
    assert_ne!(code(&denied), 0);
    assert!(!out(&denied).contains("hidden-marker"));
    let files = [
        "--read", "src/b.rs", "--read", "src/a.rs", "--run-id", "known",
    ];
    let result = read(&files);
    assert_eq!(code(&result), 0, "{}", err(&result));
    let doc: serde_json::Value = serde_json::from_str(&out(&result)).unwrap();
    assert_eq!(
        doc["requested_reads"],
        serde_json::json!(["src/b.rs", "src/a.rs"])
    );
    assert_eq!(doc["tools"]["calls"], 2);
    assert_eq!(doc["tools"]["rounds"], 1);
    assert_eq!(doc["effects"], "none");
    let requests = gateway.join().unwrap();
    assert!(!requests[0].contains("hidden-marker"));
    assert!(requests[0].find("fn b()").unwrap() < requests[0].find("fn a()").unwrap());
    let session = doc["session"].as_str().unwrap();
    assert_eq!(
        code(&read(&[&files[..], &["--session", session]].concat())),
        0
    );
    let changed = read(&[
        "--read",
        "src/a.rs",
        "--run-id",
        "known",
        "--session",
        session,
    ]);
    assert_eq!(code(&changed), 7, "{}", err(&changed));
    assert!(err(&changed).contains("different explicit reads"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tasks_list_explain_route_default_model_and_apply_overrides() {
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    fs::write(dir.join("state/guide.md"), "Private fixture guidance").unwrap();
    fs::write(dir.join("state/profiles.json"), r#"{
      "version":2,
      "profiles":{"balanced":{"sampling":{"temperature":0.7}},"precise":{"sampling":{"top_k":1}}},
      "tasks":{
        "audit":{"model":"local/vendor/model","profile":"balanced","thinking_budget":384,"instructions":"guide.md","guidance":"Trace paths."},
        "verify":{}
      },
      "overrides":[
        {"gateway":"other","model":"vendor/model","task":"audit","thinking_budget":99},
        {"gateway":"local","model":"vendor/model","task":"audit","profile":"precise","thinking_budget":512}
      ]
    }"#).unwrap();
    for (kind, id) in [
        ("gateway", "local"),
        ("model", "local/vendor/model"),
        ("profile", "balanced"),
        ("task", "audit"),
    ] {
        let output = ahi(&dir).args([kind, "list", "--json"]).output().unwrap();
        assert_eq!(code(&output), 0, "{}", err(&output));
        let ids: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();
        assert!(ids.iter().any(|s| s == id));
        assert!(!out(&output).contains("Private fixture"));
    }
    // Omit --model: task default model resolves automatically.
    let explain = ahi(&dir)
        .args([
            "exec",
            "--workdir",
            dir.join("work").to_str().unwrap(),
            "--task",
            "audit",
            "--explain-config",
        ])
        .output()
        .unwrap();
    assert_eq!(code(&explain), 0, "{}", err(&explain));
    let doc: serde_json::Value = serde_json::from_slice(&explain.stdout).unwrap();
    assert_eq!(doc["model"], "local/vendor/model");
    assert_eq!(doc["model_source"], "task");
    assert_eq!(doc["profile"], "precise");
    assert_eq!(doc["execution"], "agent");
    assert_eq!(doc["thinking_budget"], 512);
    assert_eq!(doc["matched_overrides"], 1);
    assert!(!out(&explain).contains("Private fixture"));
    let other = exec(
        &dir,
        &[
            "--task",
            "audit",
            "--profile",
            "balanced",
            "--explain-config",
        ],
    );
    let other_doc: serde_json::Value = serde_json::from_slice(&other.stdout).unwrap();
    assert_eq!(other_doc["model_source"], "command_line");
    assert_eq!(other_doc["profile"], "balanced");
    assert_eq!(code(&exec(&dir, &["--task", "missing", "--check"])), 3);

    let run = ahi(&dir)
        .args([
            "exec",
            "--workdir",
            dir.join("work").to_str().unwrap(),
            "--task",
            "audit",
            "-p",
            "inspect",
            "--run-id",
            "v2",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(code(&run), 0, "{}", err(&run));
    let doc: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(doc["requested_task"], "audit");
    assert_eq!(doc["execution"], "agent");
    let requests = gateway.join().unwrap();
    let body = request_body(&requests[0]);
    assert_eq!(body["thinking_budget"], 512);
    assert_eq!(body["top_k"], 1);
    assert!(requests[0].contains("Private fixture guidance"));
    assert!(requests[0].contains("Trace paths."));
    let session = doc["session"].as_str().unwrap();
    let retry = exec(
        &dir,
        &[
            "-p",
            "inspect",
            "--run-id",
            "v2",
            "--format",
            "json",
            "--session",
            session,
            "--task",
            "verify",
        ],
    );
    assert_eq!(code(&retry), 7, "{}", err(&retry));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn single_shot_task_preloads_any_cli_command_and_disables_further_tools() {
    use std::os::unix::fs::PermissionsExt;
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    fs::write(
        dir.join("state/profiles.json"),
        r#"{
            "version": 2,
            "tasks": {
                "summary": {
                    "command": ["./report", "fixture"],
                    "execution": "single_shot",
                    "guidance": "Answer directly from the preloaded output."
                }
            }
        }"#,
    )
    .unwrap();
    let script = dir.join("work/report");
    fs::write(&script, "#!/bin/sh\necho 'circuit-a: 87%'\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let flags = [
        "--task",
        "summary",
        "-p",
        "Why is circuit-a busy?",
        "--format",
        "json",
    ];
    // Policy still gates execution.
    let denied = exec(&dir, &flags);
    assert_ne!(code(&denied), 0);
    fs::write(
        dir.join("work/ahi.tools.yaml"),
        "version: 1\nrules:\n  - {id: report, action: command, match: {argv: [./report, fixture]}, effect: approve}\n",
    )
    .unwrap();
    let good = exec(&dir, &flags);
    assert_eq!(code(&good), 0, "{} {}", out(&good), err(&good));
    let doc: serde_json::Value = serde_json::from_slice(&good.stdout).unwrap();
    assert_eq!(doc["execution"], "single_shot");
    assert_eq!(doc["effects"], "some");
    let requests = gateway.join().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("circuit-a: 87%"));
    assert!(
        !requests[0].contains(r#""tools":"#),
        "single_shot disables further tools: {}",
        requests[0]
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_profile_configuration_is_rejected_before_inference() {
    let dir = fixture("http://127.0.0.1:1/v1");
    let file = dir.join("state/profiles.json");
    let base = serde_json::json!({
        "version": 2,
        "profiles": {"p": {}},
        "tasks": {"a": {"command": ["./run"]}}
    });
    for (path, value) in [
        ("/tasks/a", serde_json::json!({"instructions": "../secret"})),
        (
            "/tasks/a",
            serde_json::json!({"command": ["../bad"], "command_sha256": "a".repeat(64)}),
        ),
        ("/tasks/a", serde_json::json!({"reads": ["/etc/passwd"]})),
        ("/tasks/a", serde_json::json!({"thinking_budget": 0})),
        ("/tasks/a", serde_json::json!({"execution": "direct"})),
        (
            "/tasks/a",
            serde_json::json!({"command": ["./run"], "execution": "direct", "reads": ["a.txt"]}),
        ),
        ("/tasks/a", serde_json::json!({"model": "no-gateway"})),
        ("/profiles/p", serde_json::json!({"thinking": "invalid"})),
        ("/version", serde_json::json!(1)),
    ] {
        let mut cfg = base.clone();
        *cfg.pointer_mut(path).unwrap() = value;
        fs::write(&file, cfg.to_string()).unwrap();
        let result = exec(&dir, &["--explain-config", "--task", "a"]);
        assert_eq!(code(&result), 3, "{cfg} {}", err(&result));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_thinking_and_profile_override_specialized_defaults() {
    let dir = fixture("http://127.0.0.1:1/v1");
    fs::write(dir.join("state/profiles.json"),r#"{
        "version":2,
        "profiles":{"manual":{"thinking":"medium","thinking_budget":800}},
        "tasks":{"inspect":{"thinking":"low","thinking_budget":256}},
        "overrides":[
            {"model":"vendor/model","gateway":"local","task":"inspect","thinking_budget":512,"thinking":"high"},
            {"model":"vendor/model","task":"inspect","thinking_budget":384},
            {"model":"vendor/model","gateway":"local","thinking_budget":300}
        ]
    }"#).unwrap();
    let explain = |flags: &[&str]| {
        let result = exec(
            &dir,
            &[&["--task", "inspect", "--explain-config"][..], flags].concat(),
        );
        assert_eq!(code(&result), 0, "{}", err(&result));
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
    };
    let automatic = explain(&[]);
    assert_eq!(automatic["thinking_budget"], 512);
    assert_eq!(automatic["thinking"], "high");
    assert_eq!(automatic["matched_overrides"], 3);
    let manual = explain(&["--profile", "manual"]);
    assert_eq!(manual["thinking_budget"], 800);
    assert_eq!(manual["thinking"], "medium");
    let explicit = explain(&["--profile", "manual", "--thinking", "low"]);
    assert_eq!(explicit["thinking"], "low");
    assert_eq!(explicit["thinking_source"], "command_line");
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn direct_task_runs_without_model_or_prompt_checks_sha256_and_replays() {
    use std::os::unix::fs::PermissionsExt;
    let dir = fixture("http://127.0.0.1:1/v1");
    let script = dir.join("work/report");
    let source = "#!/bin/sh\nprintf 'status: ok\\n'\n";
    fs::write(&script, source).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    use sha2::Digest;
    let digest = sha2::Sha256::digest(source.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let configure = |command: serde_json::Value, hash: Option<&str>| {
        let mut task = serde_json::json!({
            "command": command,
            "execution": "direct"
        });
        if let Some(h) = hash {
            task["command_sha256"] = serde_json::json!(h);
        }
        fs::write(
            dir.join("state/profiles.json"),
            serde_json::json!({
                "version": 2,
                "tasks": {"status": task}
            })
            .to_string(),
        )
        .unwrap();
    };
    let run_direct = |extra: &[&str]| {
        ahi(&dir)
            .args([
                "exec",
                "--workdir",
                dir.join("work").to_str().unwrap(),
                "--task",
                "status",
                "--format",
                "json",
                "--run-id",
                "direct1",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    configure(serde_json::json!(["./report"]), Some(&digest));
    // Denied before policy rule exists.
    assert_ne!(code(&run_direct(&[])), 0);
    fs::write(
        dir.join("work/ahi.tools.yaml"),
        "version: 1\nrules:\n  - {id: report, action: command, match: {argv: [./report]}, effect: approve}\n  - {id: printf, action: command, match: {argv: [printf]}, effect: approve}\n",
    )
    .unwrap();
    // Succeeds with neither --model nor -p, and never contacts any provider.
    let valid_out = run_direct(&[]);
    assert_eq!(
        code(&valid_out),
        0,
        "{} {}",
        out(&valid_out),
        err(&valid_out)
    );
    let valid: serde_json::Value = serde_json::from_slice(&valid_out.stdout).unwrap();
    assert_eq!(valid["execution"], "direct");
    assert_eq!(valid["text"], "status: ok");
    assert!(valid.get("input_cache").is_none());
    assert_eq!(valid["effects"], "some");

    // Replaying the same run_id returns the recorded output without re-running.
    let replay_out = run_direct(&["--session", valid["session"].as_str().unwrap()]);
    assert_eq!(code(&replay_out), 0, "{}", err(&replay_out));
    let replay: serde_json::Value = serde_json::from_slice(&replay_out.stdout).unwrap();
    assert_eq!(replay["text"], valid["text"]);
    assert_eq!(replay["execution"], "direct");

    // A mismatched optional command_sha256 fails cleanly under policy without running the command.
    configure(serde_json::json!(["./report"]), Some(&"0".repeat(64)));
    let bad_hash = run_direct(&[]);
    assert_eq!(code(&bad_hash), 5, "{} {}", out(&bad_hash), err(&bad_hash));

    // Standard PATH CLIs (not just workspace scripts) work directly under tool_policy too.
    configure(serde_json::json!(["printf", "cli-ok\n"]), None);
    let cli_out = run_direct(&[]);
    assert_eq!(code(&cli_out), 0, "{} {}", out(&cli_out), err(&cli_out));
    let cli_doc: serde_json::Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(cli_doc["execution"], "direct");
    assert_eq!(cli_doc["text"], "cli-ok");
    fs::remove_dir_all(dir).unwrap();
}
