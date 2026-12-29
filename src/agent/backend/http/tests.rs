use super::*;
use crate::agent::backend::parse_selection;
use crate::agent::backend::sse::FRAME_CAP;
use crate::agent::backend::tool_loop::ToolRuntime;
#[cfg_attr(not(unix), allow(unused_imports))]
use crate::agent::backend::{Caller, ProposedAction, ToolDecision};
use crate::agent::message::{ChatMessage, ToolPayload, TranscriptRole};
use crate::agent::thinking::ThinkingLevel;
use crate::error::ErrorKind;
use crate::harness::{ModelMetadata, Protocol};
use crate::tools::ToolCall;
#[cfg(unix)]
use ahi_durable::ToolRecord;
use serde_json::json;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::mpsc;
use std::thread;

/// Chat Completions stream decoding with default metadata.
fn read_stream(body: &[u8], sender: &Sender<ResponseEvent>) -> Result<StreamOutcome> {
    protocol::read_stream(
        Protocol::OpenAiCompletions,
        std::io::Cursor::new(body.to_vec()),
        sender,
        &RequestContext::new(
            "fixture",
            ThinkingLevel::Off,
            &ModelMetadata::default(),
            &[],
            None,
            false,
        ),
    )
}

/// Browser-token Responses request body for a text-only request.
fn responses_request_body(request: &ChatRequest, metadata: &ModelMetadata) -> Result<Vec<u8>> {
    protocol::request_body(
        Protocol::OpenAiResponses,
        &RequestContext::new(
            &request.selection.model,
            request.thinking,
            metadata,
            &request.messages,
            None,
            true,
        ),
    )
}

const RESPONSE_SECRET_MARKER: &str = "synthetic-response-secret-marker";

// A real HTTP boundary: no credentials, external services, or paid inference.
fn server(
    status: &str,
    content_type: Option<&str>,
    body: &str,
) -> (String, thread::JoinHandle<String>) {
    let (url, handle) = server_sequence(vec![response(status, content_type, body)]);
    (url, thread::spawn(move || handle.join().unwrap().remove(0)))
}

fn response(status: &str, content_type: Option<&str>, body: &str) -> String {
    let content_type = content_type
        .map(|value| format!("Content-Type: {value}\r\n"))
        .unwrap_or_default();
    format!(
        "HTTP/1.1 {status}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn stream(body: &str) -> String {
    response("200 OK", Some("text/event-stream"), body)
}

/// Serve one response per connection, in order, and return each request.
fn server_sequence(responses: Vec<String>) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        responses
            .into_iter()
            .map(|response| serve_one(&listener, &response))
            .collect()
    });
    (url, handle)
}

fn serve_one(listener: &TcpListener, response: &str) -> String {
    serve_after(listener, response, Duration::ZERO)
}

fn serve_after(listener: &TcpListener, response: &str, delay: Duration) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no model request received"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    };
    // Accepted sockets can inherit O_NONBLOCK on macOS. The listener polls,
    // but each connected fixture request must use blocking, timed reads.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        request.push_str(&line);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    request.push_str(std::str::from_utf8(&body).unwrap());
    thread::sleep(delay);
    for fragment in response.as_bytes().chunks(7) {
        if stream.write_all(fragment).is_err() {
            break;
        }
    }
    request
}

fn failed(message: impl Into<String>, kind: ErrorKind) -> ResponseEvent {
    ResponseEvent::Failed {
        message: message.into(),
        kind,
    }
}

fn request_body(request: &str) -> serde_json::Value {
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn state_for(url: &str) -> PathBuf {
    let state = crate::fixture_directory::create_unique_fixture_directory("chat-http");
    write_models(&state, url, json!({"id": "vendor/model"}));
    state
}

fn write_models(state: &Path, url: &str, model: serde_json::Value) {
    fs::write(
        state.join("models.json"),
        json!({"providers": {"local": {
            "baseUrl": url, "api": "openai-completions", "apiKey": "gateway",
            "headers": {"X-Gateway": "gateway"}, "models": [model]
        }}})
        .to_string(),
    )
    .unwrap();
}

/// Never the process working directory: a repository `ahi.tools.yaml`
/// must not change these tests. The empty workspace enables no tools.
fn backend(state: &Path) -> HttpBackend {
    let workspace = state.join("empty-workspace");
    fs::create_dir_all(&workspace).unwrap();
    HttpBackend::new(Directories::single_root(state.to_path_buf()), false).in_workspace(workspace)
}

#[test]
fn bounded_gateway_request_can_outlast_the_agent_timeout() {
    check_slow_prefill(Duration::from_millis(80), Some(Duration::from_millis(10)));
}

#[test]
#[ignore = "126-second loopback prefill; run explicitly to exercise the real 120-second boundary"]
fn bounded_gateway_request_survives_two_minutes_without_a_first_byte() {
    check_slow_prefill(Duration::from_secs(126), None);
}

#[test]
fn interactive_headers_may_arrive_after_multiple_health_ticks() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let state = state_for(&format!("http://{}/v1", listener.local_addr().unwrap()));
    let server = thread::spawn(move || {
        serve_after(&listener, &text_stream("ready"), Duration::from_millis(150))
    });
    let events = collect(
        &mut backend(&state).with_read_poll(Duration::from_millis(10)),
        request(),
    );
    assert!(events.contains(&ResponseEvent::TextDelta("ready".into())));
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    server.join().unwrap();
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn cancelling_before_headers_closes_the_pending_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let state = state_for(&format!("http://{}/v1", listener.local_addr().unwrap()));
    let mut backend = backend(&state).with_read_poll(Duration::from_millis(20));
    let events = backend.submit(request());
    let (mut socket, _) = listener.accept().unwrap();
    read_request(&socket);
    backend.cancel();
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    while let Ok(event) = events.recv_timeout(Duration::from_secs(2)) {
        if let ResponseEvent::Failed { message, .. } = event {
            assert_eq!(message, "response cancelled");
            fs::remove_dir_all(state).unwrap();
            return;
        }
    }
    panic!("no cancellation event");
}

fn check_slow_prefill(delay: Duration, agent_timeout: Option<Duration>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let state = state_for(&format!("http://{}/v1", listener.local_addr().unwrap()));
    let server = thread::spawn(move || serve_after(&listener, &text_stream("ready"), delay));
    let budget = delay + Duration::from_secs(5);
    let mut backend = backend(&state).with_deadline(Instant::now() + budget);
    if let Some(short) = agent_timeout {
        // Exercise the same per-request override at CI speed.
        backend.agent_timeout = Some(short);
    }
    let events = backend.submit(request());
    let mut answer = String::new();
    loop {
        match events.recv_timeout(budget).unwrap() {
            ResponseEvent::TextDelta(text) => answer.push_str(&text),
            ResponseEvent::Completed => break,
            ResponseEvent::Failed { message, .. } => panic!("slow prefill failed: {message}"),
            _ => (),
        }
    }
    assert_eq!(answer, "ready");
    server.join().unwrap();
    fs::remove_dir_all(state).unwrap();
}

fn responses_fixture(body: &str) -> (Result<StreamOutcome>, Vec<ResponseEvent>, String) {
    responses_fixture_with_refresh(body, false, Some("text/event-stream; charset=utf-8"))
}

fn responses_fixture_with_refresh(
    body: &str,
    refresh: bool,
    content_type: Option<&str>,
) -> (Result<StreamOutcome>, Vec<ResponseEvent>, String) {
    browser_request_fixture(body, refresh, content_type, request())
}

fn browser_request_fixture(
    body: &str,
    refresh: bool,
    content_type: Option<&str>,
    mut input: ChatRequest,
) -> (Result<StreamOutcome>, Vec<ResponseEvent>, String) {
    let token_server = refresh.then(|| server("200 OK", Some("application/json"), r#"{"access_token":"disposable-browser-token","refresh_token":"rotated-disposable-token","expires_in":3600,"scope":"chatgpt.tokens.use.direct"}"#));
    let token_url = token_server
        .as_ref()
        .map(|(url, _)| format!("{url}/token"))
        .unwrap_or_else(|| "http://127.0.0.1:1/token".into());
    let (url, server) = server("200 OK", content_type, body);
    let state = state_for(&url);
    fs::create_dir(state.join("credentials")).unwrap();
    crate::directories::write_private(&state.join("credentials/openai.json"), json!({
        "access_token":"disposable-browser-token", "refresh_token":"disposable-refresh-token",
        "expires_in":3600, "expires_at":if refresh {0} else {i64::MAX}, "client_id":"fixture-client",
        "resource":"https://api.openai.com/v1", "scopes":["chatgpt.tokens.use.direct"], "flow":"chatgpt-direct"
    }).to_string().as_bytes()).unwrap();
    input.selection = parse_selection("openai/curated-model");
    let metadata = ModelMetadata {
        max_tokens: std::num::NonZeroU64::new(64000),
        ..Default::default()
    };
    let context = RequestContext::new(
        &input.selection.model,
        input.thinking,
        &metadata,
        &input.messages,
        None,
        true,
    );
    let body_bytes = protocol::request_body(Protocol::OpenAiResponses, &context).unwrap();
    let response = crate::harness::fixture_inference_response(
        &state,
        &body_bytes,
        &format!("{url}/responses"),
        &token_url,
    )
    .unwrap();
    let (sender, receiver) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let result = decode(
        Protocol::OpenAiResponses,
        &context,
        response,
        &sender,
        &cancel,
    );
    let events = receiver.try_iter().collect();
    let received = server.join().unwrap();
    if let Some((_, token_server)) = token_server {
        let received = token_server.join().unwrap();
        assert!(received.starts_with("POST /v1/token HTTP/1.1"));
        assert!(received.contains("refresh_token=disposable-refresh-token"));
        assert!(received.contains("client_id=fixture-client"));
        let credential: serde_json::Value =
            serde_json::from_slice(&fs::read(state.join("credentials/openai.json")).unwrap())
                .unwrap();
        assert_eq!(credential["refresh_token"], "rotated-disposable-token");
    }
    fs::remove_dir_all(state).unwrap();
    (result, events, received)
}

fn response_events(events: Vec<serde_json::Value>) -> String {
    events
        .into_iter()
        .map(|event| {
            format!(
                "event: {}\r\ndata: {event}\r\n\r\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn response_message(text: &str) -> serde_json::Value {
    json!({"id":"msg_fixture", "type":"message", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":text,"annotations":[]}]})
}

fn completed_response(output: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"type":"response.completed", "response":{"id":"resp_fixture", "status":"completed", "output":output, "usage":{"input_tokens":42,"output_tokens":7,"input_tokens_details":{"cached_tokens":12}}}})
}

fn verify_responses_http_workflow() {
    let final_item = response_message("Hello 世界");
    let mut pending = final_item.clone();
    pending["content"] = json!([]);
    pending["status"] = json!("in_progress");
    let body = response_events(vec![
        json!({"type":"response.created", "response":{"id":"resp_fixture"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":pending}),
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg_fixture","delta":"Hello "}),
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg_fixture","delta":"世界"}),
        json!({"type":"response.output_item.done","output_index":0,"item":final_item}),
        completed_response(vec![final_item]),
    ]);
    let body = format!(": {RESPONSE_SECRET_MARKER}\r\n\r\n{body}");
    let (result, events, received) =
        responses_fixture_with_refresh(&body, true, Some("text/event-stream; charset=utf-8"));
    result.unwrap();
    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("Hello ".into()),
            ResponseEvent::TextDelta("世界".into()),
            ResponseEvent::Usage {
                input_tokens: 42,
                output_tokens: 7,
                cached_input_tokens: Some(12),
                cost_usd: None
            }
        ]
    );
    let (result, mislabeled_events, _) =
        responses_fixture_with_refresh(&body, false, Some("application/json"));
    result.expect("valid completed SSE must be accepted despite application/json Content-Type");
    assert_eq!(mislabeled_events, events);
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-synthetic-response-secret-marker"),
    ] {
        let (result, alternate_events, _) =
            responses_fixture_with_refresh(&body, false, content_type);
        result.expect(
            "valid completed SSE must be accepted despite missing or incorrect Content-Type",
        );
        assert_eq!(alternate_events, events);
        assert!(!format!("{alternate_events:?}").contains(RESPONSE_SECRET_MARKER));
    }
    let (headers, body) = received.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("POST /v1/responses HTTP/1.1"));
    assert!(headers
        .to_ascii_lowercase()
        .contains("authorization: bearer disposable-browser-token"));
    assert!(!headers.to_ascii_lowercase().contains("chatgpt-account-id"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).unwrap(),
        json!({
            "model":"curated-model", "stream":true,"store":false,"instructions":crate::system_prompt::CORE,
            "input":[{"role":"user","content":[{"type":"input_text","text":"first"}]},{"role":"assistant","content":"previous reply"},{"role":"user","content":[{"type":"input_text","text":"why?"}]}]
        })
    );
    let metadata = serde_json::from_value::<crate::harness::ModelMetadata>(
        json!({"reasoning":true,"maxTokens":20,"compat":{"supportsReasoningEffort":true}}),
    )
    .unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&responses_request_body(&request(), &metadata).unwrap()).unwrap();
    assert_eq!(body["reasoning"], json!({"effort":"medium"}));
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert!(body.get("max_output_tokens").is_none());
    let metadata = serde_json::from_value::<crate::harness::ModelMetadata>(
        json!({"inputLimits":{"maxRequestBytes":1}}),
    )
    .unwrap();
    assert!(responses_request_body(&request(), &metadata).is_err());
}

fn verify_responses_http_failures() {
    let item = response_message("partial");
    let added = json!({"type":"response.output_item.added","output_index":0,"item":item});
    let delta = json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg_fixture","delta":"partial"});
    for (body, expected) in [
        (
            "data: private upstream text\n\n".to_owned(),
            "invalid or conflicting",
        ),
        (
            response_events(vec![added.clone(), delta.clone()]),
            "ended before a terminal",
        ),
        (
            response_events(vec![
                json!({"type":"error","message":"private upstream text"}),
            ]),
            "streaming failure",
        ),
        (
            response_events(vec![
                json!({"type":"response.failed","response":{"error":{"message":"private upstream text"}}}),
            ]),
            "streaming failure",
        ),
        (
            response_events(vec![
                json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
            ]),
            "output limit. Ask for a shorter answer",
        ),
        (
            response_events(vec![
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":""}}),
                json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{","status":"incomplete"}}),
                json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
            ]),
            "No tool calls from this reply ran",
        ),
        // A contradictory completion must never authorize an unfinished item,
        // even if its arguments happen to be valid JSON.
        (
            response_events(vec![
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":""}}),
                json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{}","status":"incomplete"}}),
                completed_response(vec![]),
            ]),
            "invalid or conflicting",
        ),
        (
            response_events(vec![
                json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}),
            ]),
            "incomplete",
        ),
        (
            response_events(vec![
                json!({"type":"response.refusal.delta","delta":"private upstream text"}),
            ]),
            "refused",
        ),
        (
            response_events(vec![
                added.clone(),
                delta,
                completed_response(vec![item.clone()]),
            ]),
            "unfinished",
        ),
        (
            response_events(vec![added.clone(), added]),
            "invalid or conflicting",
        ),
        (
            response_events(vec![
                json!({"type":"response.completed","response":{"id":"resp_fixture","status":"in_progress","output":[]}}),
            ]),
            "invalid or conflicting",
        ),
        (
            response_events(vec![
                json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed","output":[],"error":{"message":"private upstream text"}}}),
            ]),
            "invalid or conflicting",
        ),
        (
            response_events(vec![
                json!({"type":"response.output_item.added","output_index":0,"item":response_message("")}),
                json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_fixture","role":"assistant","status":"completed","content":[{"type":"refusal","refusal":"private upstream text"}]}}),
            ]),
            "refused",
        ),
        (
            format!("data: {}\n\n", "x".repeat(FRAME_CAP as usize + 1)),
            "size limit",
        ),
    ] {
        let body = format!(": {RESPONSE_SECRET_MARKER}\n\n{body}");
        let (result, events, _) = responses_fixture(&body);
        let diagnostic = result.unwrap_err().to_string();
        assert!(diagnostic.contains(expected), "{diagnostic}");
        assert!(diagnostic.contains("HTTP 200; Content-Type: text/event-stream"));
        assert!(!diagnostic.contains("private upstream text"));
        assert!(!diagnostic.contains(RESPONSE_SECRET_MARKER));
        assert!(!format!("{events:?}").contains(RESPONSE_SECRET_MARKER));
        assert!(!events.iter().any(|event| matches!(
            event,
            ResponseEvent::Completed | ResponseEvent::ToolCallsRequested { .. }
        )));
    }
    let bodies = [
        (
            json!({"error":{"message":RESPONSE_SECRET_MARKER,"code":RESPONSE_SECRET_MARKER,"param":RESPONSE_SECRET_MARKER}}).to_string(),
            "non-SSE JSON-like body",
        ),
        (
            serde_json::to_string_pretty(&completed_response(vec![response_message(RESPONSE_SECRET_MARKER)])["response"]).unwrap(),
            "non-SSE JSON-like body",
        ),
        (
            format!(" \r\n<!DOCTYPE html><html><body>Access denied: {RESPONSE_SECRET_MARKER}</body></html>"),
            "non-SSE HTML/markup body",
        ),
        (
            format!("data: {RESPONSE_SECRET_MARKER}\n\n"),
            "invalid or conflicting",
        ),
        (
            response_events(vec![json!({"type":"response.created","response":{"id":"resp_fixture"},"private":RESPONSE_SECRET_MARKER})]),
            "ended before a terminal",
        ),
        (
            format!("data: {{\"type\":\"response.completed\",\"private\":\"{RESPONSE_SECRET_MARKER}\"}}"),
            "ended before a terminal",
        ),
    ];
    for (content_type, category) in [
        (Some("text/event-stream"), "text/event-stream"),
        (Some("APPLICATION/JSON; charset=utf-8"), "application/json"),
        (Some("text/html"), "text/html"),
        (Some("text/plain"), "text/plain"),
        (Some("application/octet-stream"), "application/octet-stream"),
        (None, "missing"),
        (
            Some("application/x-synthetic-response-secret-marker; token=synthetic-header-secret"),
            "other",
        ),
        (
            Some("text/event-stream; token=synthetic-response-secret-marker"),
            "text/event-stream",
        ),
    ] {
        for (body, expected) in &bodies {
            let (result, events, _) = responses_fixture_with_refresh(body, false, content_type);
            let diagnostic = result.unwrap_err().to_string();
            assert!(diagnostic.contains(expected), "{diagnostic}");
            assert!(
                diagnostic.contains(&format!("HTTP 200; Content-Type: {category})")),
                "{diagnostic}"
            );
            assert!(!diagnostic.contains(RESPONSE_SECRET_MARKER));
            assert!(!diagnostic.contains("synthetic-header-secret"));
            assert!(events.is_empty(), "{events:?}");
            assert!(!format!("{events:?}").contains(RESPONSE_SECRET_MARKER));
        }
    }
}

fn verify_responses_tool_requests() {
    let first = json!({"type":"function_call","id":"fc_first","call_id":"call_first","name":"read_file","arguments":"{\"path\":\"src/世界.rs\"}"});
    let second = json!({"type":"function_call","id":"fc_second","call_id":"call_second","name":"read_file","arguments":"{}"});
    let mut pending = first.clone();
    pending["arguments"] = json!("");
    let body = response_events(vec![
        json!({"type":"response.output_item.added","output_index":0,"item":pending}),
        json!({"type":"response.output_item.added","output_index":1,"item":second}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_first","delta":"{\"path\":"}),
        json!({"type":"response.output_item.done","output_index":1,"item":second}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_first","delta":"\"src/世界.rs\"}"}),
        json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_first","arguments":first["arguments"]}),
        json!({"type":"response.output_item.done","output_index":0,"item":first}),
        completed_response(vec![first.clone(), second.clone()]),
    ]);
    let (result, events, _) = responses_fixture(&body);
    // The parser yields validated calls; only the turn loop may run them,
    // and only through the same policy gate as every other protocol.
    let StreamOutcome::ToolCalls {
        text,
        calls,
        native,
    } = result.unwrap()
    else {
        panic!("expected validated tool calls");
    };
    assert!(text.is_empty());
    assert!(
        calls.len() == 2
            && calls[0].id == "call_first"
            && calls[0].arguments["path"] == "src/世界.rs"
    );
    // The terminal output items travel with the calls for native replay.
    let native = native.expect("native output items");
    assert_eq!(native.protocol, Protocol::OpenAiResponses);
    assert_eq!(native.items.len(), 2);
    assert_eq!(native.items[0]["call_id"], "call_first");
    assert!(matches!(&events[..], [ResponseEvent::Usage { .. }]));

    let mut follow = request();
    let mut assistant = ChatMessage::new(TranscriptRole::Assistant, text);
    assistant.tool = Some(ToolPayload::Calls {
        calls: calls.clone(),
        native: Some(native),
    });
    follow.messages.push(assistant);
    for call in calls {
        let mut tool = ChatMessage::new(TranscriptRole::Tool { exit_code: 0 }, "terminal preview");
        tool.tool = Some(ToolPayload::Result {
            call_id: call.id,
            name: call.name,
            content: "fixture result".into(),
        });
        follow.messages.push(tool);
    }
    let (_, _, received) = browser_request_fixture(&body, false, Some("text/event-stream"), follow);
    let sent = request_body(&received);
    assert_eq!(sent["instructions"], crate::system_prompt::CORE);
    assert_one_core_prompt(&sent);
    assert_eq!(
        sent["input"].as_array().unwrap().last().unwrap(),
        &json!({"type":"function_call_output","call_id":"call_second","output":"fixture result"})
    );
    assert!(sent.get("max_output_tokens").is_none());
    for (first, second, complete) in [
        (first.clone(), second.clone(), false),
        (
            {
                let mut value = first.clone();
                value["status"] = json!("in_progress");
                value
            },
            second.clone(),
            true,
        ),
        (
            {
                let mut value = first.clone();
                value["arguments"] = json!("[\"private\"]");
                value
            },
            second.clone(),
            true,
        ),
        (
            first.clone(),
            {
                let mut value = second.clone();
                value["call_id"] = json!("call_first");
                value
            },
            true,
        ),
        (
            first.clone(),
            {
                let mut value = second;
                value["name"] = json!("invalid name");
                value
            },
            true,
        ),
    ] {
        let mut events = vec![
            json!({"type":"response.output_item.added","output_index":0,"item":first}),
            json!({"type":"response.output_item.added","output_index":1,"item":second}),
        ];
        if complete {
            events.push(json!({"type":"response.output_item.done","output_index":0,"item":first}));
            events.push(json!({"type":"response.output_item.done","output_index":1,"item":second}));
        }
        events.push(completed_response(vec![first, second]));
        let (result, events, _) = responses_fixture(&response_events(events));
        assert!(result.is_err());
        assert!(!events
            .iter()
            .any(|event| matches!(event, ResponseEvent::ToolCallsRequested { .. })));
    }
}

fn assert_one_core_prompt(body: &serde_json::Value) {
    let encoded = json!(crate::system_prompt::CORE).to_string();
    assert_eq!(
        body.to_string()
            .matches(&encoded[1..encoded.len() - 1])
            .count(),
        1
    );
    let instructions = body
        .get("instructions")
        .or_else(|| body.get("system"))
        .unwrap_or(&body["messages"][0]["content"]);
    assert!(instructions
        .as_str()
        .unwrap()
        .starts_with(crate::system_prompt::CORE));
}

fn request() -> ChatRequest {
    ChatRequest {
        mode: Default::default(),
        skills: Vec::new(),
        selection: parse_selection("local/vendor/model"),
        thinking: ThinkingLevel::Medium,
        messages: vec![
            ChatMessage {
                role: TranscriptRole::Operator,
                text: "first".into(),
                tool: None,
                detail: None,
                elapsed: None,
            },
            ChatMessage {
                role: TranscriptRole::Assistant,
                text: "previous reply".into(),
                tool: None,
                detail: None,
                elapsed: None,
            },
            ChatMessage {
                role: TranscriptRole::Notice,
                text: "not for the model".into(),
                tool: None,
                detail: None,
                elapsed: None,
            },
            ChatMessage {
                role: TranscriptRole::Operator,
                text: "why?".into(),
                tool: None,
                detail: None,
                elapsed: None,
            },
        ],
    }
}

fn collect(backend: &mut HttpBackend, request: ChatRequest) -> Vec<ResponseEvent> {
    collect_events(backend.submit(request))
}

fn collect_events(receiver: Receiver<ResponseEvent>) -> Vec<ResponseEvent> {
    let mut events = Vec::new();
    loop {
        let event = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        let done = matches!(
            event,
            ResponseEvent::Completed | ResponseEvent::Failed { .. }
        );
        events.push(event);
        if done {
            assert!(matches!(
                receiver.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ));
            return events;
        }
    }
}

#[test]
fn gateway_streams_model_text_and_real_usage_with_conversation_history() {
    verify_responses_http_workflow();
    let body = concat!(
        ": keepalive\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"世界\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":12}}}\n\n",
        "data: [DONE]\n\n"
    );
    let (url, server) = server("200 OK", Some("text/event-stream; charset=utf-8"), body);
    let state = state_for(&url);
    let events = collect(&mut backend(&state), request());
    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("Hello ".into()),
            ResponseEvent::TextDelta("世界".into()),
            ResponseEvent::Usage {
                input_tokens: 42,
                output_tokens: 7,
                cached_input_tokens: Some(12),
                cost_usd: None
            },
            ResponseEvent::Completed,
        ]
    );
    let received = server.join().unwrap();
    let (headers, body) = received.split_once("\r\n\r\n").unwrap();
    assert!(
        headers.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"),
        "{headers}"
    );
    assert!(headers
        .to_ascii_lowercase()
        .contains("authorization: bearer gateway\r\n"));
    // The last header line has no trailing CRLF after the split.
    assert!(
        format!("{}\r\n", headers.to_ascii_lowercase()).contains("x-gateway: gateway\r\n"),
        "{headers}"
    );
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_one_core_prompt(&body);
    assert_eq!(
        body,
        json!({
            "model": "vendor/model", "stream": true, "stream_options": {"include_usage": true},
            "messages": [
                {"role": "system", "content": body["messages"][0]["content"]},
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "previous reply"},
                {"role": "user", "content": "why?"}
            ]
        })
    );
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn failures_do_not_echo_upstream_secrets_or_claim_completion() {
    verify_responses_http_failures();
    for (status, content_type, body, expected) in [
        (
            "401 Unauthorized",
            "application/json",
            "secret-token",
            "model request failed (HTTP 401); no automatic retry was attempted; check the provider's apiKey or headers in models.json",
        ),
        (
            "302 Found",
            "text/plain",
            "secret-token",
            "model request failed (HTTP 302); no automatic retry was attempted",
        ),
        (
            "200 OK",
            "application/json",
            "secret-token",
            "model response must be text/event-stream",
        ),
        (
            "200 OK",
            "text/event-stream",
            "data: secret-token\n\n",
            "invalid model response event",
        ),
        (
            "200 OK",
            "text/event-stream",
            "data: {\"error\":\"secret-token\"}\n\n",
            "model returned a streaming error",
        ),
        (
            "200 OK",
            "text/event-stream",
            "data: [DONE]\n\n",
            "model stream completed without a finish reason",
        ),
        (
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "model response ended before [DONE]",
        ),
        (
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
            "model finished tool calls without any calls",
        ),
    ] {
        let (url, server) = server(status, Some(content_type), body);
        let state = state_for(&url);
        let events = collect(&mut backend(&state), request());
        assert!(
            matches!(events.last(), Some(ResponseEvent::Failed { message, kind }) if message == expected && (*kind == ErrorKind::Auth) == expected.contains("401")),
            "{events:?}"
        );
        server.join().unwrap();
        fs::remove_dir_all(state).unwrap();
    }
}

fn tool_stream(chunks: &[serde_json::Value], reason: &str) -> String {
    let mut body = String::new();
    for calls in chunks {
        body.push_str(&format!(
            "data: {}\n\n",
            json!({"choices": [{"index": 0, "delta": {"tool_calls": calls}}]})
        ));
    }
    body.push_str(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
    ));
    body
}

#[test]
fn fragmented_parallel_tool_calls_are_validated_but_never_executed() {
    verify_responses_tool_requests();
    let body = tool_stream(
        &[
            json!([
                {"index": 1, "id": "call_b", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":"}},
                {"index": 0, "id": "call_a", "type": "function", "function": {"name": "read_", "arguments": "{\"path\":\"src/"}}
            ]),
            json!([
                {"index": 0, "function": {"name": "file", "arguments": "main.rs\"}"}},
                {"index": 1, "function": {"arguments": "\"echo secret\"}"}}
            ]),
        ],
        "tool_calls",
    );
    let (url, server) = server("200 OK", Some("text/event-stream"), &body);
    let state = state_for(&url);
    let events = collect(&mut backend(&state), request());
    assert_eq!(events, vec![
        ResponseEvent::ToolCallsRequested {
            calls: vec![
                ToolCall { id: "call_a".into(), name: "read_file".into(), arguments: serde_json::from_value(json!({"path": "src/main.rs"})).unwrap() },
                ToolCall { id: "call_b".into(), name: "bash".into(), arguments: serde_json::from_value(json!({"command": "echo secret"})).unwrap() }
            ],
            native: None,
        },
        failed("tool execution is disabled: no ahi.modes.yaml rule approves a builtin tool in this working directory", ErrorKind::Policy)
    ]);
    let received = server.join().unwrap();
    let (_, body) = received.split_once("\r\n\r\n").unwrap();
    // Without an approving ahi.tools.yaml rule, no tools are advertised.
    assert!(serde_json::from_str::<serde_json::Value>(body)
        .unwrap()
        .get("tools")
        .is_none());
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn malformed_or_ambiguous_tool_calls_never_reach_the_policy_boundary() {
    let valid = json!({"index": 0, "id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "{}"}});
    for (chunks, reason, expected) in [
        (
            vec![
                json!([{ "index": 0, "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]),
            ],
            "tool_calls",
            "model tool call has no id",
        ),
        (
            vec![
                json!([valid.clone(), {"index": 1, "id": "call_a", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]),
            ],
            "tool_calls",
            "model tool call ids are not unique",
        ),
        (
            vec![
                json!([valid.clone()]),
                json!([{"index": 0, "id": "changed"}]),
            ],
            "tool_calls",
            "invalid or changing model tool call id",
        ),
        (
            vec![
                json!([{"index": 0, "id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "[\"private\"]"}}]),
            ],
            "tool_calls",
            "model tool arguments must be a JSON object",
        ),
        (
            vec![json!([{"index": 32}])],
            "tool_calls",
            "model tool call index exceeds limit",
        ),
        (
            vec![
                json!([{"index": 0, "id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "x".repeat(65537)}}]),
            ],
            "tool_calls",
            "model tool arguments exceed limit",
        ),
        (
            vec![json!([valid])],
            "stop",
            "model tool calls require the tool_calls finish reason",
        ),
    ] {
        let body = tool_stream(&chunks, reason);
        let (sender, receiver) = mpsc::channel();
        let result = read_stream(body.as_bytes(), &sender);
        assert_eq!(result.err().unwrap().to_string(), expected);
        assert_eq!(receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    }
}

#[test]
fn openai_credentials_and_stale_selections_fail_before_network() {
    let state = state_for("http://127.0.0.1:1/v1");
    let mut backend = backend(&state);
    let mut input = request();
    input.selection = parse_selection("openai/gpt-4.1");
    // OpenAI is implicit, so an unconfigured entry is a stale curated
    // selection, not a missing gateway.
    assert_eq!(
        collect(&mut backend, input.clone()),
        vec![failed(
            "selected model is no longer curated in models.json; reopen /model",
            ErrorKind::Other
        )]
    );
    input.selection = parse_selection("missing/gpt-4.1");
    assert_eq!(
        collect(&mut backend, input.clone()),
        vec![failed(
            "selected gateway is not registered in models.json",
            ErrorKind::Other
        )]
    );
    input.selection = parse_selection("openai/gpt-4.1");
    let configured = json!({"providers":{"openai":{"baseUrl":"https://api.openai.com/v1","api":"openai-completions","models":[{"id":"gpt-4.1"}]}}});
    fs::write(state.join("models.json"), configured.to_string()).unwrap();
    assert_eq!(
        collect(&mut backend, input.clone()),
        vec![failed(
            "OpenAI credential unavailable: run ahi login",
            ErrorKind::Auth
        )]
    );
    fs::create_dir(state.join("credentials")).unwrap();
    crate::directories::write_private(
        &state.join("credentials/openai.json"),
        b"{\"flow\":\"legacy\"}",
    )
    .unwrap();
    assert_eq!(
        collect(&mut backend, input.clone()),
        vec![failed(
            "run ahi login to migrate to the current OpenAI flow",
            ErrorKind::Auth
        )]
    );
    for field in ["baseUrl", "apiKey", "headers", "api"] {
        let mut conflict = configured.clone();
        conflict["providers"]["openai"][field] = match field {
            "baseUrl" => json!("http://127.0.0.1:1/v1"),
            "headers" => json!({"Authorization":"$UNSET_INFERENCE_FIXTURE"}),
            "api" => json!("anthropic-messages"),
            _ => json!("$UNSET_INFERENCE_FIXTURE"),
        };
        fs::write(state.join("models.json"), conflict.to_string()).unwrap();
        let events = collect(&mut backend, input.clone());
        assert!(
            matches!(&events[..], [ResponseEvent::Failed { message, .. }] if message.contains("conflict") || message.contains("browser credentials require") || message.contains("api must be openai-completions")),
            "{events:?}"
        );
    }
    fs::write(state.join("models.json"), json!({"providers":{"local":{"baseUrl":"http://127.0.0.1:1/v1","api":"openai-completions","models":[{"id":"vendor/model"}]}}}).to_string()).unwrap();
    let mut input = request();
    input.selection.model = "removed".into();
    assert_eq!(
        collect(&mut backend, input),
        vec![failed(
            "selected model is no longer curated in models.json; reopen /model",
            ErrorKind::Other
        )]
    );
    fs::remove_dir_all(state).unwrap();
}

// ---- Tool loop: policy, approval, execution, and resubmission ----

struct ToolFixture {
    root: PathBuf,
    state: PathBuf,
    workspace: PathBuf,
}

impl ToolFixture {
    fn new(url: &str, actions: &str, model: serde_json::Value) -> Self {
        let root = crate::fixture_directory::create_unique_fixture_directory("chat-tools");
        let (state, workspace) = (root.join("state"), root.join("workspace"));
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::create_dir_all(&state).unwrap();
        write_models(&state, url, model);
        fs::write(workspace.join("ahi.tools.yaml"), actions).unwrap();
        fs::write(workspace.join("src/a.rs"), "fn a() {}\n").unwrap();
        fs::write(workspace.join("src/b.rs"), "fn b() {}\n").unwrap();
        fs::write(workspace.join("secret"), "secret-value\n").unwrap();
        Self {
            root,
            state,
            workspace,
        }
    }

    fn backend(&self) -> HttpBackend {
        HttpBackend::new(Directories::single_root(self.state.clone()), false)
            .in_workspace(self.workspace.clone())
    }
}

impl Drop for ToolFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const APPROVE_READS: &str = "version: 1\nrules:\n\
    - {id: reads, action: tool_call, match: {tool: read_file, path: src}, effect: approve}\n\
    - {id: no-secret, action: tool_call, match: {tool: read_file, path: secret}, effect: deny}\n";

const ASK_ALL: &str = "version: 1\nrules:\n\
    - {id: ask-read, action: tool_call, match: {tool: read_file}, effect: approve, ask: true}\n\
    - {id: ask-list, action: tool_call, match: {tool: list_dir}, effect: approve, ask: true}\n";

fn calls_stream(calls: &[(&str, &str, serde_json::Value)]) -> String {
    let deltas: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({"index": index, "id": id, "type": "function",
                   "function": {"name": name, "arguments": arguments.to_string()}})
        })
        .collect();
    stream(&tool_stream(&[json!(deltas)], "tool_calls"))
}

#[test]
fn read_only_blocks_effects_even_under_a_permissive_policy_and_read_write_is_explicit() {
    for mode in [
        crate::tool_policy::ExecutionMode::ReadOnly,
        crate::tool_policy::ExecutionMode::ReadWrite,
    ] {
        let mut calls = vec![
            ("read", "read_file", json!({"path":"src/a.rs"})),
            (
                "write",
                "write_file",
                json!({"path":"src/new.rs", "content":"new"}),
            ),
            ("secret", "read_file", json!({"path":"secret"})),
        ];
        if mode == crate::tool_policy::ExecutionMode::ReadOnly {
            calls.extend([
                ("cmd", "run_command", json!({"argv":["echo", "hello"]})),
                (
                    "script",
                    "run_command",
                    json!({"skill":"operator/test", "script":"scripts/check"}),
                ),
                (
                    "delegate",
                    "delegate",
                    json!({"local_profile":"workspace", "prompt":"change files"}),
                ),
            ]);
        }
        let (url, server) = server_sequence(vec![calls_stream(&calls), text_stream("done")]);
        let effect = if mode == crate::tool_policy::ExecutionMode::ReadOnly {
            "approve"
        } else {
            "deny"
        };
        let policy = format!("version: 1\nrules:\n- {{id: reads, action: tool_call, match: {{tool: read_file}}, effect: approve}}\n- {{id: secret, action: tool_call, match: {{tool: read_file, path: secret}}, effect: deny}}\n- {{id: edits, action: file_write, match: {{}}, effect: {effect}}}\n");
        let fixture = ToolFixture::new(&url, &policy, json!({"id":"vendor/model"}));
        let mut input = request();
        input.mode = mode.clone();
        let (events, _) = collect_answering(&mut fixture.backend(), input, vec![]);
        let outcomes = results(&events);
        assert!(outcomes[0].2.contains("fn a() {}"));
        if mode == crate::tool_policy::ExecutionMode::ReadOnly {
            assert_eq!(
                outcomes
                    .iter()
                    .skip(1)
                    .map(|result| result.1)
                    .collect::<Vec<_>>(),
                [126, 0, 126, 126, 126]
            );
            assert!(!fixture.workspace.join("src/new.rs").exists());
        } else {
            assert_eq!(
                fs::read_to_string(fixture.workspace.join("src/new.rs")).unwrap(),
                "new"
            );
            assert!(
                outcomes[2].2.contains("secret-value"),
                "explicit bypass ignores the custom deny"
            );
        }
        let requests = server.join().unwrap();
        let schemas = advertised_tools(&request_body(&requests[0]));
        if mode == crate::tool_policy::ExecutionMode::ReadOnly {
            assert!(schemas.iter().any(|name| name == "read_file"));
            assert!(schemas.iter().all(|name| mode.allows(name)));
        } else {
            assert!(schemas.contains(&"write_file".to_string()));
        }
    }
}

#[test]
fn full_access_alone_lets_file_tools_name_host_paths_and_says_so_in_schemas() {
    let outside = crate::fixture_directory::create_unique_fixture_directory("chat-host")
        .canonicalize()
        .unwrap();
    fs::write(outside.join("notes.txt"), "host-only\n").unwrap();
    let outside_file = outside.join("notes.txt").to_str().unwrap().to_string();
    for mode in [
        crate::tool_policy::ExecutionMode::ReadWrite,
        crate::tool_policy::ExecutionMode::FullAccess,
    ] {
        let calls = vec![
            ("inside", "read_file", json!({"path":"src/a.rs"})),
            ("outside", "read_file", json!({"path": outside_file})),
            (
                "dotdot",
                "read_file",
                json!({"path": "/definitely/../nowhere"}),
            ),
        ];
        let (url, server) = server_sequence(vec![calls_stream(&calls), text_stream("done")]);
        // Both built-ins bypass the custom rules the same way; the only
        // difference under test is the path contract.
        let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id":"vendor/model"}));
        let mut input = request();
        input.mode = mode.clone();
        let (events, _) = collect_answering(&mut fixture.backend(), input, vec![]);
        let outcomes = results(&events);
        assert!(outcomes[0].2.contains("fn a() {}"), "{mode:?}");
        if mode == crate::tool_policy::ExecutionMode::FullAccess {
            assert_eq!(outcomes[1].1, 0, "{mode:?}: {}", outcomes[1].2);
            assert!(outcomes[1].2.contains("host-only"));
        } else {
            assert_eq!(outcomes[1].1, 1, "{mode:?}: {}", outcomes[1].2);
            assert!(outcomes[1].2.contains("relative to the working directory"));
        }
        // An absolute path the lexical step cannot normalize fails the same
        // way in both; nothing on disk is consulted for it.
        assert_eq!(outcomes[2].1, 1);
        let requests = server.join().unwrap();
        let tools = request_body(&requests[0])["tools"].clone();
        let read_file = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == "read_file")
            .unwrap();
        let description = read_file["function"]["description"].as_str().unwrap();
        assert_eq!(
            description.contains("absolute host path"),
            mode == crate::tool_policy::ExecutionMode::FullAccess,
            "{mode:?}: {description}"
        );
    }
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn cancelling_a_turn_closes_the_connection_at_the_next_read_and_never_completes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let delta = |text: &str| {
            format!(
                "data: {}\n\n",
                json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]})
            )
        };
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        stream.write_all(delta("partial").as_bytes()).unwrap();
        // The client cancels while this read is blocked; the next bytes are
        // what let it notice, and they must not reach the transcript.
        thread::sleep(Duration::from_millis(400));
        let _ = stream.write_all(delta(" more").as_bytes());
        let started = std::time::Instant::now();
        let mut byte = [0u8; 1];
        let closed = matches!(stream.read(&mut byte), Ok(0) | Err(_));
        (closed, started.elapsed())
    });
    let state = state_for(&url);
    let mut backend = backend(&state);
    let receiver = backend.submit(request());
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
            ResponseEvent::TextDelta(text) => {
                assert_eq!(text, "partial");
                break;
            }
            ResponseEvent::ContextWindow(_) | ResponseEvent::Usage { .. } => {}
            other => panic!("unexpected event before the first delta: {other:?}"),
        }
    }
    backend.cancel();
    let mut events = Vec::new();
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(event) => {
                let done = matches!(
                    event,
                    ResponseEvent::Completed | ResponseEvent::Failed { .. }
                );
                events.push(event);
                if done {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("worker did not stop after cancel"),
        }
    }
    assert!(!events
        .iter()
        .any(|event| matches!(event, ResponseEvent::Completed)));
    assert!(
        matches!(events.last(), Some(ResponseEvent::Failed { message, .. }) if message == "response cancelled"),
        "{events:?}"
    );
    assert!(!events
        .iter()
        .any(|event| matches!(event, ResponseEvent::TextDelta(text) if text == " more")));
    let (closed, waited) = server.join().unwrap();
    assert!(closed, "the client kept the connection open after cancel");
    assert!(waited < Duration::from_secs(3), "close took {waited:?}");
    let _ = fs::remove_dir_all(state);
}

/// Read one fixture request to its end so the server can control the
/// response timing afterwards.
fn read_request(stream: &std::net::TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
}

/// One Chat Completions delta that closes the stream with a finish reason.
fn delta_with_finish(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]})
    )
}

/// An interactive request has no total budget: a silent prefill outlasting
/// the per-read poll keeps waiting and completes when bytes finally arrive.
#[test]
fn a_silent_stream_outlasts_the_read_poll_and_completes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&stream);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        // Silent four times longer than the 50 ms poll below. A total
        // request budget of this scale would end the stream here.
        thread::sleep(Duration::from_millis(200));
        stream
            .write_all(delta_with_finish("ready").as_bytes())
            .unwrap();
        let _ = stream.write_all(b"data: [DONE]\n\n");
    });
    let state = state_for(&url);
    let mut backend = backend(&state).with_read_poll(Duration::from_millis(50));
    let events = collect(&mut backend, request());
    let answer = events
        .iter()
        .filter_map(|event| match event {
            ResponseEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(answer, "ready");
    assert!(
        events
            .last()
            .is_some_and(|event| matches!(event, ResponseEvent::Completed)),
        "{events:?}"
    );
    server.join().unwrap();
    let _ = fs::remove_dir_all(state);
}

/// Cancel ends a turn whose upstream has gone silent: the poll notices the
/// cancel without any further bytes, and the connection closes.
#[test]
fn cancelling_a_silent_stream_closes_the_connection_without_more_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&stream);
        let delta = |text: &str| {
            format!(
                "data: {}\n\n",
                json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]})
            )
        };
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        stream.write_all(delta("partial").as_bytes()).unwrap();
        // The client cancels while this read is blocked, and no further
        // bytes ever come: the poll must close the connection anyway.
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let started = std::time::Instant::now();
        let mut byte = [0u8; 1];
        let closed = matches!(stream.read(&mut byte), Ok(0) | Err(_));
        (closed, started.elapsed())
    });
    let state = state_for(&url);
    let mut backend = backend(&state).with_read_poll(Duration::from_millis(50));
    let receiver = backend.submit(request());
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
            ResponseEvent::TextDelta(text) => {
                assert_eq!(text, "partial");
                break;
            }
            ResponseEvent::ContextWindow(_) | ResponseEvent::Usage { .. } => {}
            other => panic!("unexpected event before the first delta: {other:?}"),
        }
    }
    backend.cancel();
    let mut events = Vec::new();
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(event) => {
                let done = matches!(
                    event,
                    ResponseEvent::Completed | ResponseEvent::Failed { .. }
                );
                events.push(event);
                if done {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("worker did not stop after cancel"),
        }
    }
    assert!(
        matches!(events.last(), Some(ResponseEvent::Failed { message, .. }) if message == "response cancelled"),
        "{events:?}"
    );
    let (closed, waited) = server.join().unwrap();
    assert!(
        closed,
        "the client kept the silent connection open after cancel"
    );
    assert!(waited < Duration::from_secs(2), "close took {waited:?}");
    let _ = fs::remove_dir_all(state);
}

/// An explicit turn deadline still bounds the request: a bounded turn keeps
/// one total budget covering connection, request, and response, expiring
/// just after the deadline even though the stream stays silent.
#[test]
fn a_turn_deadline_still_ends_a_silent_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&stream);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        // Headers only, then silence for the whole test.
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut byte = [0u8; 1];
        let _ = stream.read(&mut byte);
    });
    let state = state_for(&url);
    let mut backend = backend(&state).with_deadline(Instant::now() + Duration::from_millis(300));
    let started = Instant::now();
    let events = collect(&mut backend, request());
    assert!(
        matches!(events.last(), Some(ResponseEvent::Failed { kind, .. }) if matches!(kind, ErrorKind::Transport)),
        "{events:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "the request ended before its deadline: {:?}",
        started.elapsed()
    );
    server.join().unwrap();
    let _ = fs::remove_dir_all(state);
}

/// A loopback port with nothing listening: bind, read the port, drop.
fn unused_port_url() -> (String, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    (format!("http://127.0.0.1:{port}/v1"), port)
}

#[test]
fn an_unreachable_gateway_gets_three_connection_attempts_then_a_transport_failure() {
    let (url, _) = unused_port_url();
    let state = state_for(&url);
    let started = std::time::Instant::now();
    let events = collect(&mut backend(&state), request());
    let elapsed = started.elapsed();
    let reconnects: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ResponseEvent::Reconnecting { attempt, attempts } => Some((*attempt, *attempts)),
            _ => None,
        })
        .collect();
    assert_eq!(reconnects, [(2, 3), (3, 3)]);
    assert!(
        matches!(
            events.last(),
            Some(ResponseEvent::Failed { message, kind: ErrorKind::Transport })
                if message.starts_with("cannot reach the gateway after 3 connection attempts")
        ),
        "{events:?}"
    );
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn a_gateway_that_comes_up_during_the_backoff_serves_the_turn() {
    let (url, port) = unused_port_url();
    let state = state_for(&url);
    let mut backend = backend(&state);
    let receiver = backend.submit(request());
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
        ResponseEvent::Reconnecting {
            attempt: 2,
            attempts: 3,
        }
    );
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || serve_one(&listener, &text_stream("late but here")));
    let events = collect_events(receiver);
    assert!(events
        .iter()
        .any(|event| matches!(event, ResponseEvent::TextDelta(text) if text == "late but here")));
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let received = server.join().unwrap();
    assert!(received.starts_with("POST /v1/chat/completions HTTP/1.1"));
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn cancelling_during_the_backoff_ends_the_turn_without_another_attempt() {
    let (url, _) = unused_port_url();
    let state = state_for(&url);
    let mut backend = backend(&state);
    let receiver = backend.submit(request());
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
            ResponseEvent::Reconnecting { attempt: 2, .. } => break,
            ResponseEvent::ContextWindow(_) => {}
            other => panic!("unexpected event: {other:?}"),
        }
    }
    let started = std::time::Instant::now();
    backend.cancel();
    let last = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        matches!(&last, ResponseEvent::Failed { message, .. } if message == "response cancelled"),
        "{last:?}"
    );
    // Well inside the 250 ms pause: the cancel unparked the waiting worker.
    assert!(started.elapsed() < Duration::from_millis(200));
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn an_authentication_failure_names_the_credential_source_and_never_its_value() {
    for (api_key, headers, expected_hint) in [
        (
            json!("$AHI_TEST_GATEWAY_KEY"),
            json!({}),
            "check the AHI_TEST_GATEWAY_KEY environment variable this gateway's credential is read from",
        ),
        // Header values are the `gateway` marker or `$NAME`; models.json never
        // holds a literal secret.
        (
            json!(null),
            json!({"X-Token": "gateway"}),
            "check the provider's apiKey or headers in models.json",
        ),
        (
            json!(null),
            json!({}),
            "this gateway is configured without a credential; add apiKey or headers in models.json",
        ),
    ] {
        let (url, server) = server("403 Forbidden", Some("application/json"), "secret-body");
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-auth-hint");
        let mut provider = json!({
            "baseUrl": url, "api": "openai-completions", "headers": headers,
            "models": [{"id": "vendor/model"}]
        });
        if !api_key.is_null() {
            provider["apiKey"] = api_key;
        }
        fs::write(
            state.join("models.json"),
            json!({"providers": {"local": provider}}).to_string(),
        )
        .unwrap();
        // The variable exists only inside the resolver; the hint must carry
        // its name and nothing of its value.
        let events = {
            let _guard = EnvGuard::set("AHI_TEST_GATEWAY_KEY", "gateway-secret-value");
            collect(&mut backend(&state), request())
        };
        match events.last() {
            Some(ResponseEvent::Failed { message, kind }) => {
                assert_eq!(*kind, ErrorKind::Auth, "{message}");
                assert_eq!(
                    message,
                    &format!(
                        "model request failed (HTTP 403); no automatic retry was attempted; {expected_hint}"
                    )
                );
                assert!(!message.contains("secret"));
            }
            other => panic!("{other:?}"),
        }
        server.join().unwrap();
        fs::remove_dir_all(state).unwrap();
    }
}

/// Set an environment variable for one scope. Tests that read the environment
/// run in parallel, so the name is unique to this test.
struct EnvGuard(&'static str);

impl EnvGuard {
    fn set(name: &'static str, value: &str) -> Self {
        std::env::set_var(name, value);
        Self(name)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.0);
    }
}

fn text_stream(text: &str) -> String {
    stream(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]})
    ))
}

/// Collect a turn, answering approvals in order. `None` drops the reply.
/// Returns the non-approval events and the proposed actions of each approval.
fn collect_answering(
    backend: &mut HttpBackend,
    request: ChatRequest,
    mut answers: Vec<Option<Vec<ToolDecision>>>,
) -> (Vec<ResponseEvent>, Vec<Vec<ProposedAction>>) {
    answers.reverse();
    let receiver = backend.submit(request);
    let (mut events, mut approvals) = (Vec::new(), Vec::new());
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
            ResponseEvent::ToolApprovalRequested(approval) => {
                approvals.push(approval.calls);
                match answers.pop().expect("unexpected approval request") {
                    Some(decisions) => approval.reply.send(decisions),
                    None => drop(approval.reply),
                }
            }
            event => {
                let done = matches!(
                    event,
                    ResponseEvent::Completed | ResponseEvent::Failed { .. }
                );
                events.push(event);
                if done {
                    assert!(answers.is_empty(), "unused approval answers");
                    return (events, approvals);
                }
            }
        }
    }
}

fn results(events: &[ResponseEvent]) -> Vec<(String, i32, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            ResponseEvent::ToolResult {
                call_id,
                exit_code,
                content,
                ..
            } => Some((call_id.clone(), *exit_code, content.clone())),
            _ => None,
        })
        .collect()
}

/// Tool durations are wall time; zero them so events compare exactly.
fn without_timing(events: Vec<ResponseEvent>) -> Vec<ResponseEvent> {
    events
        .into_iter()
        .map(|event| match event {
            ResponseEvent::ToolResult {
                call_id,
                tool,
                output,
                content,
                exit_code,
                detail,
                ..
            } => ResponseEvent::ToolResult {
                call_id,
                tool,
                output,
                content,
                exit_code,
                detail,
                elapsed: std::time::Duration::ZERO,
                record: None,
            },
            other => other,
        })
        .collect()
}

fn returns(events: &[ResponseEvent]) -> usize {
    events
        .iter()
        .filter(|event| **event == ResponseEvent::ToolCallReturned)
        .count()
}

#[test]
fn an_approve_rule_runs_the_call_and_resubmits_the_exchange() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[("call_a", "read_file", json!({"path": "./src/a.rs"}))]),
        text_stream("done"),
    ]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id": "vendor/model"}));
    let (events, approvals) = collect_answering(&mut fixture.backend(), request(), vec![]);
    assert!(approvals.is_empty());
    assert_eq!(
        without_timing(events),
        vec![
            ResponseEvent::ToolCallsRequested {
                calls: vec![crate::tools::call(
                    "call_a",
                    "read_file",
                    json!({"path": "./src/a.rs"})
                )],
                native: None,
            },
            ResponseEvent::ToolResult {
                call_id: "call_a".into(),
                tool: "read_file".into(),
                output: "read_file src/a.rs\n[lines 1-1 of 1]\nfn a() {}".into(),
                content: "[lines 1-1 of 1]\n1 | fn a() {}\n".into(),
                exit_code: 0,
                detail: Some(ahi_durable::ToolDetail::Read {
                    offset: None,
                    limit: None,
                    lines: 1,
                }),
                elapsed: std::time::Duration::ZERO,
                record: None,
            },
            ResponseEvent::ToolCallReturned,
            ResponseEvent::TextDelta("done".into()),
            ResponseEvent::Completed,
        ]
    );
    let requests = server.join().unwrap();
    let (first, second) = (request_body(&requests[0]), request_body(&requests[1]));
    let advertised: Vec<_> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(advertised, ["read_file"]);
    assert_eq!(first["tools"], second["tools"]);
    let messages = second["messages"].as_array().unwrap();
    for body in [&first, &second] {
        assert_eq!(body["messages"][0]["role"], "system");
        assert_one_core_prompt(body);
    }
    assert_eq!(messages.len(), 6);
    assert_eq!(messages[..4], first["messages"].as_array().unwrap()[..]);
    assert_eq!(
        messages[4],
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": "call_a", "type": "function",
            "function": {"name": "read_file", "arguments": "{\"path\":\"./src/a.rs\"}"}
        }]})
    );
    assert_eq!(
        messages[5],
        json!({"role": "tool", "tool_call_id": "call_a", "content": "[lines 1-1 of 1]\n1 | fn a() {}\n"})
    );
}

#[test]
fn every_call_gets_a_result_and_diagnostics_never_echo_raw_arguments() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            ("c1", "bash", json!({"command": "echo raw-secret"})),
            ("c2", "read_file", json!({"path": "../raw-escape"})),
            ("c3", "read_file", json!({"path": "secret"})),
            ("c4", "read_file", json!({"path": "SECRET"})),
            ("c5", "list_dir", json!({})),
            ("c6", "read_file", json!({"path": "src/a.rs"})),
        ]),
        text_stream("ok"),
    ]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id": "vendor/model"}));
    let (events, _) = collect_answering(&mut fixture.backend(), request(), vec![]);
    assert_eq!(
        results(&events),
        vec![
            ("c1".into(), 1, "error: unknown tool".into()),
            (
                "c2".into(),
                1,
                "error: path must be relative to the working directory, without `..`".into()
            ),
            ("c3".into(), 126, "denied: denied by rule no-secret".into()),
            ("c4".into(), 126, "denied: denied by rule no-secret".into()),
            (
                "c5".into(),
                126,
                "denied: no policy rule allows this call".into()
            ),
            ("c6".into(), 0, "[lines 1-1 of 1]\n1 | fn a() {}\n".into()),
        ]
    );
    assert_eq!(returns(&events), 6);
    for event in &events {
        if let ResponseEvent::ToolResult { output, .. } = event {
            assert!(!output.contains("raw-"), "{output}");
        }
    }
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let second = request_body(&server.join().unwrap()[1]);
    let tool_messages = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .count();
    assert_eq!(tool_messages, 6);
}

#[test]
fn operator_decisions_approve_deny_and_grant_for_the_session() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            ("c1", "read_file", json!({"path": "src/a.rs"})),
            ("c2", "list_dir", json!({"path": "src"})),
            ("c3", "read_file", json!({"path": "secret"})),
        ]),
        // Covered by the session grant from c1: no second approval.
        calls_stream(&[("c4", "read_file", json!({"path": "src/b.rs"}))]),
        text_stream("done"),
    ]);
    let fixture = ToolFixture::new(&url, ASK_ALL, json!({"id": "vendor/model"}));
    let (events, approvals) = collect_answering(
        &mut fixture.backend(),
        request(),
        vec![Some(vec![
            ToolDecision::ApproveForSession,
            ToolDecision::Approve,
            ToolDecision::Deny,
        ])],
    );
    assert_eq!(
        approvals,
        vec![vec![
            ProposedAction {
                call_id: "c1".into(),
                tool: "read_file".into(),
                target: "src/a.rs".into(),
                grant_prefix: "src".into(),
                detail: String::new(),
            },
            ProposedAction {
                call_id: "c2".into(),
                tool: "list_dir".into(),
                target: "src".into(),
                grant_prefix: "src".into(),
                detail: String::new(),
            },
            ProposedAction {
                call_id: "c3".into(),
                tool: "read_file".into(),
                target: "secret".into(),
                grant_prefix: "".into(),
                detail: String::new(),
            },
        ]]
    );
    assert_eq!(
        results(&events),
        vec![
            ("c1".into(), 0, "[lines 1-1 of 1]\n1 | fn a() {}\n".into()),
            ("c2".into(), 0, "a.rs\nb.rs".into()),
            ("c3".into(), 126, "denied: denied by the operator".into()),
            ("c4".into(), 0, "[lines 1-1 of 1]\n1 | fn b() {}\n".into()),
        ]
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    assert_eq!(server.join().unwrap().len(), 3);
}

#[test]
fn file_write_rules_edit_and_create_with_line_counts_and_an_audit_line() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            (
                "c1",
                "edit_file",
                json!({"path": "src/a.rs", "old": "fn a() {}", "new": "fn a() {}\nfn a2() {}"}),
            ),
            (
                "c2",
                "write_file",
                json!({"path": "src/new.rs", "content": "// new\n"}),
            ),
            (
                "c3",
                "write_file",
                json!({"path": "ahi.tools.yaml", "content": "version: 1\n"}),
            ),
            (
                "c4",
                "edit_file",
                json!({"path": "secret", "old": "secret", "new": "x"}),
            ),
            (
                "c5",
                "edit_lines",
                json!({"path": "src/b.rs", "edits": [{"start_line": 1, "new": ""}]}),
            ),
        ]),
        text_stream("done"),
    ]);
    let policy = "version: 1\nrules:\n\
        - {id: edit-src, action: file_write, match: {tool: edit_file, path: src}, effect: approve, ask: true}\n\
        - {id: new-src, action: file_write, match: {tool: write_file, path: src}, effect: approve}\n\
        - {id: line-edit, action: file_write, match: {tool: edit_lines, path: src}, effect: approve}\n";
    let fixture = ToolFixture::new(&url, policy, json!({"id": "vendor/model"}));
    let (events, approvals) = collect_answering(
        &mut fixture.backend(),
        request(),
        vec![Some(vec![ToolDecision::Approve])],
    );
    assert_eq!(
        approvals,
        vec![vec![ProposedAction {
            call_id: "c1".into(),
            tool: "edit_file".into(),
            target: "src/a.rs".into(),
            grant_prefix: "src".into(),
            detail: "+2 -1 lines".into(),
        }]],
        "only the ask rule prompts, and the prompt carries counts, not text"
    );
    assert_eq!(
        results(&events),
        vec![
            (
                "c1".into(),
                0,
                "edited a.rs: 1 replacement, +2 -1 lines".into()
            ),
            ("c2".into(), 0, "created new.rs: 1 line".into()),
            (
                "c3".into(),
                1,
                "error: path is protected: AGENTS.md, ahi policy files, hook configuration, .gitignore, .git, .agents/skills, and .ahi/skills are never written by file tools".into()
            ),
            (
                "c4".into(),
                126,
                "denied: no policy rule allows this call".into()
            ),
            (
                "c5".into(),
                0,
                "edited b.rs: 1 hunk, +0 -1 lines\n@@ -1,1 +0,0 @@\n".into()
            ),
        ]
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("src/a.rs")).unwrap(),
        "fn a() {}\nfn a2() {}\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("src/new.rs")).unwrap(),
        "// new\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("ahi.tools.yaml")).unwrap(),
        policy,
        "the policy file is untouched"
    );
    let audit = fs::read_to_string(fixture.state.join("audit.log")).unwrap();
    let lines: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "{audit}");
    assert_eq!(lines[0]["tool"], "edit_file");
    assert_eq!(lines[0]["path"], "src/a.rs");
    assert_eq!(lines[0]["outcome"], "ok");
    assert_eq!(lines[0]["origin"], "tui");
    assert!(lines[0]["run_id"].is_null());
    assert_eq!(lines[0]["lines_added"], 2);
    assert!(lines[0]["before"].is_string() && lines[0]["after"].is_string());
    assert_eq!(lines[1]["tool"], "write_file");
    assert!(lines[1]["before"].is_null());
    assert!(
        !audit.contains("fn a2"),
        "no file contents in the audit log"
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!requests[1].contains("fn b()"));
    assert!(fs::read(fixture.workspace.join("src/b.rs"))
        .unwrap()
        .is_empty());
}

#[cfg(unix)]
#[test]
fn command_rules_match_argv_prefixes_show_the_command_and_grant_the_rule_prefix() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            (
                "c1",
                "run_command",
                json!({"argv": ["sh", "-c", "printf hel; printf lo"]}),
            ),
            ("c2", "run_command", json!({"argv": ["true"]})),
            (
                "c3",
                "run_command",
                json!({"argv": ["sh", "-c", "exit 2"], "path": "src"}),
            ),
            ("c4", "run_command", json!({"argv": ["rm", "-rf", "x"]})),
        ]),
        // Covered by the session grant from c1: the rule's prefix [sh],
        // not the exact command, so a different sh invocation runs too.
        calls_stream(&[(
            "c5",
            "run_command",
            json!({"argv": ["sh", "-c", "printf again"]}),
        )]),
        text_stream("done"),
    ]);
    let policy = "version: 1\nrules:\n\
        - {id: shell, action: command, match: {argv: [sh]}, effect: approve, ask: true}\n\
        - {id: noop, action: command, match: {argv: ['true']}, effect: approve}\n\
        - {id: no-rm, action: command, match: {argv: [rm]}, effect: deny}\n";
    let fixture = ToolFixture::new(&url, policy, json!({"id": "vendor/model"}));
    let (events, approvals) = collect_answering(
        &mut fixture.backend(),
        request(),
        vec![Some(vec![
            ToolDecision::ApproveForSession,
            ToolDecision::Approve,
        ])],
    );
    assert_eq!(
        approvals,
        vec![vec![
            ProposedAction {
                call_id: "c1".into(),
                tool: "run_command".into(),
                target: ".".into(),
                grant_prefix: "".into(),
                detail: "sh -c 'printf hel; printf lo'".into(),
            },
            ProposedAction {
                call_id: "c3".into(),
                tool: "run_command".into(),
                target: "src".into(),
                grant_prefix: "src".into(),
                detail: "sh -c 'exit 2'".into(),
            },
        ]],
        "the prompt shows the command line; approved and denied calls do not prompt"
    );
    assert_eq!(
        results(&events),
        vec![
            ("c1".into(), 0, "exit 0\n--- stdout\nhello".into()),
            ("c2".into(), 0, "exit 0 (no output)".into()),
            ("c3".into(), 2, "exit 2 (no output)".into()),
            ("c4".into(), 126, "denied: denied by rule no-rm".into()),
            ("c5".into(), 0, "exit 0\n--- stdout\nagain".into()),
        ]
    );
    let audit = fs::read_to_string(fixture.state.join("audit.log")).unwrap();
    let lines: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4, "{audit}");
    assert_eq!(lines[0]["tool"], "run_command");
    assert_eq!(
        lines[0]["argv"],
        json!(["sh", "-c", "printf hel; printf lo"])
    );
    assert_eq!(lines[0]["exit_code"], 0);
    assert_eq!(lines[2]["cwd"], "src");
    assert_eq!(lines[2]["exit_code"], 2);
    assert!(!audit.contains("hello"), "output is not logged");
    let records: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ResponseEvent::ToolResult { record, .. } => Some(record.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(records.len(), 5);
    assert!(
        matches!(
            records[0],
            Some(ToolRecord::Command { argv, cwd, outcome, ran: Some(true), exit_code: Some(0), .. })
                if argv[0] == "sh" && cwd.is_empty() && outcome == "ok"
        ),
        "{:?}",
        records[0]
    );
    assert_eq!(records[3], None, "a denial has no record");
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    server.join().unwrap();
}

/// Cancelling in the middle of a batch: the running command is killed with
/// everything it spawned, the calls after it never start, and the turn ends
/// as cancelled. The caller's run id reaches the audit log on the way.
#[cfg(unix)]
#[test]
fn cancelling_during_a_batch_kills_the_command_tree_and_runs_nothing_more() {
    let (url, _server) = server_sequence(vec![
        calls_stream(&[
            (
                "c1",
                "run_command",
                // The grandchild would hold stdout open past a kill of the
                // shell alone, and the call would not return for 30 s.
                json!({"argv": ["sh", "-c", "sleep 30 & sleep 30"]}),
            ),
            (
                "c2",
                "write_file",
                json!({"path": "src/after.rs", "content": "// late\n"}),
            ),
        ]),
        text_stream("never"),
    ]);
    let policy = "version: 1\nrules:\n\
        - {id: shell, action: command, match: {argv: [sh]}, effect: approve}\n\
        - {id: new-src, action: file_write, match: {tool: write_file, path: src}, effect: approve}\n";
    let fixture = ToolFixture::new(&url, policy, json!({"id": "vendor/model"}));
    let mut backend = fixture.backend().with_caller(Caller {
        origin: crate::agent::Origin::Exec,
        run_id: Some("run-7".into()),
    });
    let receiver = backend.submit(request());
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
            ResponseEvent::ToolCallsRequested { .. } => break,
            ResponseEvent::ContextWindow(_) | ResponseEvent::Usage { .. } => {}
            other => panic!("unexpected event before the calls: {other:?}"),
        }
    }
    thread::sleep(Duration::from_millis(300));
    let cancelled_at = std::time::Instant::now();
    backend.cancel();
    let events = collect_events(receiver);
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(5),
        "the kill did not take the grandchild: {:?}",
        cancelled_at.elapsed()
    );
    assert_eq!(
        results(&events),
        vec![
            ("c1".into(), 1, "error: command cancelled and killed".into()),
            (
                "c2".into(),
                126,
                "denied: turn cancelled before this call started".into()
            ),
        ]
    );
    assert!(
        !fixture.workspace.join("src/after.rs").exists(),
        "a write after the cancel"
    );
    assert!(
        matches!(events.last(), Some(ResponseEvent::Failed { message, .. }) if message == "response cancelled"),
        "{events:?}"
    );
    let audit = fs::read_to_string(fixture.state.join("audit.log")).unwrap();
    let lines: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "only the command that ran is audited: {audit}"
    );
    assert_eq!(lines[0]["origin"], "exec");
    assert_eq!(lines[0]["run_id"], "run-7");
    assert_eq!(lines[0]["outcome"], "command cancelled and killed");
    assert!(lines[0]["exit_code"].is_null());
    let record = events.iter().find_map(|event| match event {
        ResponseEvent::ToolResult {
            record: Some(record),
            ..
        } => Some(record.as_ref().clone()),
        _ => None,
    });
    assert!(
        matches!(
            &record,
            Some(ToolRecord::Command {
                ran: Some(true),
                exit_code: None,
                ..
            })
        ),
        "{record:?}"
    );
    assert_eq!(record.unwrap().effect(), Some(true));
}

/// A turn deadline clamps a command's own timeout and refuses calls that
/// would start after it.
#[cfg(unix)]
#[test]
fn a_turn_deadline_clamps_commands_and_refuses_late_calls() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            // Clamped from 600 s to the 2 s that remain, so killed at 2 s.
            (
                "c1",
                "run_command",
                json!({"argv": ["sleep", "30"], "timeout": 600}),
            ),
            // Starts inside the deadline and ends past it.
            ("c2", "run_command", json!({"argv": ["sleep", "0.5"]})),
            // Would start past the deadline: refused, no process.
            ("c3", "run_command", json!({"argv": ["true"]})),
        ]),
        text_stream("done"),
    ]);
    let policy = "version: 1\nrules:\n\
        - {id: sleep, action: command, match: {argv: [sleep]}, effect: approve}\n\
        - {id: noop, action: command, match: {argv: ['true']}, effect: approve}\n";
    let fixture = ToolFixture::new(&url, policy, json!({"id": "vendor/model"}));
    let mut backend = fixture
        .backend()
        .with_deadline(std::time::Instant::now() + Duration::from_millis(2300));
    let started = std::time::Instant::now();
    let events = collect(&mut backend, request());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        results(&events),
        vec![
            (
                "c1".into(),
                1,
                "error: command timed out and was killed".into()
            ),
            ("c2".into(), 0, "exit 0 (no output)".into()),
            (
                "c3".into(),
                1,
                "error: deadline reached: the turn's time ran out before this call started".into()
            ),
        ]
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    server.join().unwrap();
}

#[test]
fn a_session_grant_carries_across_turns_but_not_to_another_gateway_or_destination() {
    // One server, one destination, for every turn below: a grant is bound to
    // the exact destination, so each turn must reach the same URL.
    let (url, _server) = server_sequence(vec![
        calls_stream(&[("c1", "read_file", json!({"path": "src/a.rs"}))]),
        text_stream("granted"),
        calls_stream(&[("c2", "read_file", json!({"path": "src/b.rs"}))]),
        text_stream("reused"),
        calls_stream(&[("c3", "read_file", json!({"path": "secret"}))]),
        text_stream("asked"),
        calls_stream(&[("c4", "read_file", json!({"path": "src/b.rs"}))]),
        text_stream("asked again"),
    ]);
    let fixture = ToolFixture::new(&url, ASK_ALL, json!({"id": "vendor/model"}));
    let provider = |url: &str| {
        json!({"baseUrl": url, "api": "openai-completions", "apiKey": "gateway",
               "models": [{"id": "vendor/model"}]})
    };
    let write = |local: &str, other: &str| {
        fs::write(
            fixture.state.join("models.json"),
            json!({"providers": {"local": provider(local), "other": provider(other)}}).to_string(),
        )
        .unwrap()
    };
    write(&url, &url);
    let mut backend = fixture.backend();
    let (_, approvals) = collect_answering(
        &mut backend,
        request(),
        vec![Some(vec![ToolDecision::ApproveForSession])],
    );
    assert_eq!(approvals.len(), 1);

    // Same backend, later turn, same gateway and destination: the grant
    // covers src/ silently.
    let (events, approvals) = collect_answering(&mut backend, request(), vec![]);
    assert!(approvals.is_empty());
    assert_eq!(
        results(&events),
        vec![("c2".into(), 0, "[lines 1-1 of 1]\n1 | fn b() {}\n".into())]
    );

    // Outside the granted prefix it still asks.
    let (_, approvals) = collect_answering(
        &mut backend,
        request(),
        vec![Some(vec![ToolDecision::Deny])],
    );
    assert_eq!(approvals.len(), 1);

    // Another gateway would receive the file, so the grant does not apply.
    let mut other = request();
    other.selection = parse_selection("other/vendor/model");
    let (events, approvals) =
        collect_answering(&mut backend, other, vec![Some(vec![ToolDecision::Deny])]);
    assert_eq!(approvals.len(), 1);
    assert_eq!(
        results(&events),
        vec![("c4".into(), 126, "denied: denied by the operator".into())]
    );

    // The same gateway id reconfigured to a different URL is a different
    // destination; the grant does not follow the id there.
    let (moved, _moved) = server_sequence(vec![
        calls_stream(&[("c5", "read_file", json!({"path": "src/b.rs"}))]),
        text_stream("asked at the new destination"),
    ]);
    write(&moved, &url);
    let (events, approvals) = collect_answering(
        &mut backend,
        request(),
        vec![Some(vec![ToolDecision::Deny])],
    );
    assert_eq!(approvals.len(), 1);
    assert_eq!(
        results(&events),
        vec![("c5".into(), 126, "denied: denied by the operator".into())]
    );
}

#[test]
fn a_dropped_approval_denies_the_batch_and_ends_the_turn() {
    let (url, server) = server_sequence(vec![calls_stream(&[
        ("c1", "read_file", json!({"path": "src/a.rs"})),
        ("c2", "list_dir", json!({})),
    ])]);
    let fixture = ToolFixture::new(&url, ASK_ALL, json!({"id": "vendor/model"}));
    let (events, approvals) = collect_answering(&mut fixture.backend(), request(), vec![None]);
    assert_eq!(approvals[0].len(), 2);
    assert_eq!(
        results(&events),
        vec![
            ("c1".into(), 126, "denied: approval cancelled".into()),
            ("c2".into(), 126, "denied: approval cancelled".into()),
        ]
    );
    assert_eq!(returns(&events), 2);
    assert_eq!(
        events.last(),
        Some(&failed(
            "tool approval was cancelled; no further calls ran",
            ErrorKind::Other
        ))
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn batched_reads_observe_the_preceding_write_and_keep_their_call_ids() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            ("before", "read_file", json!({"path":"src/a.rs"})),
            ("missing", "read_file", json!({"path":"src/missing.rs"})),
            (
                "update",
                "write_file",
                json!({"path":"src/a.rs","content":"updated\n","overwrite":true}),
            ),
            ("after", "read_file", json!({"path":"src/a.rs"})),
            ("other", "read_file", json!({"path":"src/b.rs"})),
        ]),
        text_stream("ok"),
    ]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id":"vendor/model"}));
    let mut input = request();
    input.mode = crate::tool_policy::ExecutionMode::ReadWrite;
    let outcomes = results(&collect(&mut fixture.backend(), input));
    let ids: Vec<_> = outcomes
        .iter()
        .map(|(id, code, _)| (id.as_str(), *code))
        .collect();
    assert_eq!(
        ids,
        [
            ("before", 0),
            ("missing", 1),
            ("update", 0),
            ("after", 0),
            ("other", 0)
        ]
    );
    assert!(outcomes[0].2.contains("fn a() {}"));
    assert_eq!(outcomes[3].2, "[lines 1-1 of 1]\n1 | updated\n");
    let requests = server.join().unwrap();
    let continuation = request_body(&requests[1]);
    let messages: Vec<_> = continuation["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            (
                message["tool_call_id"].as_str().unwrap(),
                message["content"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        messages,
        outcomes
            .iter()
            .map(|(id, _, content)| (id.as_str(), content.as_str()))
            .collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "measure real filesystem reads on a machine with at least two available CPUs"]
fn measure_parallel_read_batch() {
    let fixture = ToolFixture::new(
        "http://127.0.0.1",
        APPROVE_READS,
        json!({"id":"vendor/model"}),
    );
    let line = format!("{}\n", "x".repeat(255));
    let contents = line.repeat(16 * 1024);
    let calls: Vec<_> = (0..8)
        .map(|index| {
            let path = format!("src/input-{index}");
            fs::write(fixture.workspace.join(&path), &contents).unwrap();
            crate::tools::call(
                &format!("read-{index}"),
                "read_file",
                json!({"path":path,"limit":1}),
            )
        })
        .collect();
    let paths = crate::system_prompt::DiscoveryPaths::discover(&fixture.workspace, None).unwrap();
    let mut runtime = ToolRuntime::load(
        &paths,
        &Directories::single_root(fixture.state.clone()),
        "fixture",
        "fixture",
        Default::default(),
        None,
        TurnContext {
            recorded: false,
            frozen: None,
            scratch: Default::default(),
            local_delegator: None,
            mode: crate::tool_policy::ExecutionMode::Policy,
            reads: Vec::new(),
            task: None,
            profile: None,
            resolved: None,
            caller: Default::default(),
            deadline: None,
            cancel: Default::default(),
        },
    )
    .unwrap()
    .unwrap();
    let mut measure = |batch_size| {
        let (sender, _receiver) = std::sync::mpsc::channel();
        let started = Instant::now();
        let mut duration = Duration::ZERO;
        for batch in calls.chunks(batch_size) {
            let results = runtime.run_round(batch, &sender).unwrap();
            assert_eq!(results.len(), batch.len());
            for result in results {
                assert_eq!(
                    result.role,
                    crate::agent::message::TranscriptRole::Tool { exit_code: 0 }
                );
                duration += result.elapsed.unwrap();
            }
        }
        (started.elapsed(), duration)
    };
    let _ = measure(1);
    let mut sequential = Vec::new();
    let mut parallel = Vec::new();
    for _ in 0..3 {
        sequential.push(measure(1).0);
        parallel.push(measure(calls.len()));
    }
    sequential.sort_unstable();
    parallel.sort_unstable();
    let (batch_wall, read_sum) = parallel[1];
    eprintln!("Eight 4 MiB reads, median of three runs: sequential {:?}, batch {batch_wall:?}, sum of concurrent read durations {read_sum:?}", sequential[1]);
    assert!(read_sum > batch_wall, "the read durations did not overlap");
}

#[test]
fn repeated_tool_calls_continue_past_eight_rounds_and_complete() {
    let mut responses: Vec<_> = (0..12)
        .map(|n| calls_stream(&[(&format!("c{n}"), "read_file", json!({"path": "src/a.rs"}))]))
        .collect();
    responses.push(text_stream("done"));
    let (url, server) = server_sequence(responses);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id": "vendor/model"}));
    let (events, _) = collect_answering(&mut fixture.backend(), request(), vec![]);
    let outcomes = results(&events);
    assert_eq!(
        outcomes,
        (0..12)
            .map(|n| (
                format!("c{n}"),
                0,
                "[lines 1-1 of 1]\n1 | fn a() {}\n".into()
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(returns(&events), 12);
    assert!(events.contains(&ResponseEvent::TextDelta("done".into())));
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 13);
    let mut prefix = Vec::new();
    for (index, request) in requests.iter().enumerate() {
        let body = request_body(request);
        let messages = body["messages"].as_array().unwrap();
        assert!(messages.starts_with(&prefix));
        prefix.clone_from(messages);
        assert_eq!(
            request.matches("[Repeated retrieval:").count(),
            index.saturating_sub(1)
        );
    }
}

#[test]
fn a_resubmission_over_max_request_bytes_fails_before_network() {
    let (url, server) = server_sequence(vec![calls_stream(&[
        ("c1", "read_file", json!({"path": "src/big.txt"})),
        ("c2", "read_file", json!({"path": "src/restricted-0"})),
    ])]);
    let mut policy = APPROVE_READS.to_owned();
    for index in 0..64 {
        policy.push_str(&format!(
            "- {{id: deny-{index}, action: tool_call, match: {{tool: read_file, path: src/restricted-{index}}}, effect: deny}}\n"
        ));
    }
    let fixture = ToolFixture::new(
        &url,
        &policy,
        json!({"id": "vendor/model", "inputLimits": {"maxRequestBytes": 4096}}),
    );
    let operator_directory = fixture.state.join("operator-home/.agents");
    fs::create_dir_all(&operator_directory).unwrap();
    fs::write(
        operator_directory.join("AGENTS.md"),
        "Operator guidance marker.",
    )
    .unwrap();
    fs::write(
        fixture.workspace.join("AGENTS.md"),
        "Repository guidance marker.",
    )
    .unwrap();
    fs::write(fixture.workspace.join("src/big.txt"), "x".repeat(8192)).unwrap();
    let (events, _) = collect_answering(&mut fixture.backend(), request(), vec![]);
    let outcomes = results(&events);
    assert_eq!(outcomes[0].1, 0);
    assert!(outcomes[0].2.contains(&"x".repeat(4096)));
    assert_eq!(
        outcomes[1],
        ("c2".into(), 126, "denied: denied by rule deny-0".into())
    );
    assert!(
        matches!(
            events.last(),
            Some(ResponseEvent::Failed { message, kind: ErrorKind::Limit })
                if message.starts_with("model request is ")
                    && message.ends_with(" bytes, over inputLimits.maxRequestBytes (4096); /clear the conversation, send a shorter message, or select another model")
        ),
        "{events:?}"
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    let body = request_body(&requests[0]);
    let instructions = body["messages"][0]["content"].as_str().unwrap();
    assert!(instructions.contains("Operator guidance marker."));
    assert!(instructions.contains("Repository guidance marker."));
    assert!(!instructions.contains("src/restricted-"));
}

#[test]
fn tools_never_read_the_state_directory_inside_the_workspace() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[("c1", "read_file", json!({"path": "src/state/models.json"}))]),
        text_stream("done"),
    ]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id": "vendor/model"}));
    // Run with the state directory nested inside an approved prefix.
    let nested = fixture.workspace.join("src/state");
    fs::rename(&fixture.state, &nested).unwrap();
    let mut backend = HttpBackend::new(Directories::single_root(nested), false)
        .in_workspace(fixture.workspace.clone());
    let (events, _) = collect_answering(&mut backend, request(), vec![]);
    assert_eq!(
        results(&events),
        vec![(
            "c1".into(),
            1,
            "error: path is inside ahi's own directories, which tools cannot read".into()
        )]
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    server.join().unwrap();
}

#[test]
fn earlier_tool_exchanges_replay_on_the_next_turn() {
    let (url, server) = server_sequence(vec![text_stream("again")]);
    let state = state_for(&url);
    let mut assistant = ChatMessage::new(TranscriptRole::Assistant, "checking");
    assistant.tool = Some(ToolPayload::Calls {
        calls: vec![crate::tools::call(
            "call_a",
            "read_file",
            json!({"path": "a"}),
        )],
        native: None,
    });
    let mut result = ChatMessage::new(TranscriptRole::Tool { exit_code: 0 }, "preview only");
    result.tool = Some(ToolPayload::Result {
        call_id: "call_a".into(),
        name: "read_file".into(),
        content: "model content".into(),
    });
    let mut input = request();
    input.messages = vec![
        ChatMessage::new(TranscriptRole::Operator, "first"),
        assistant,
        result,
        ChatMessage::new(TranscriptRole::Assistant, "answer"),
        ChatMessage::new(TranscriptRole::Operator, "next"),
    ];
    assert_eq!(
        collect(&mut backend(&state), input).last(),
        Some(&ResponseEvent::Completed)
    );
    let body = request_body(&server.join().unwrap()[0]);
    assert_one_core_prompt(&body);
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": body["messages"][0]["content"]},
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "checking", "tool_calls": [{"id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a\"}"}}]},
            {"role": "tool", "tool_call_id": "call_a", "content": "model content"},
            {"role": "assistant", "content": "answer"},
            {"role": "user", "content": "next"}
        ])
    );
    assert!(body.get("tools").is_none());
    fs::remove_dir_all(state).unwrap();
}

// ---- Other wire protocols through the same loop ----

fn anthropic_events(events: &[serde_json::Value]) -> String {
    stream(
        &events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>(),
    )
}

fn anthropic_text(text: &str) -> String {
    anthropic_events(&[
        json!({"type":"message_start","message":{"id":"msg_1","role":"assistant","usage":{"input_tokens":20,"cache_read_input_tokens":5}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ])
}

fn anthropic_tool_use(id: &str, name: &str, input: &str) -> String {
    anthropic_events(&[
        json!({"type":"message_start","message":{"id":"msg_1","role":"assistant","usage":{"input_tokens":20}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
        json!({"type":"message_stop"}),
    ])
}

fn write_protocol_models(state: &Path, url: &str, api: &str) {
    fs::write(
        state.join("models.json"),
        json!({"providers": {"local": {
            "baseUrl": url, "api": api, "apiKey": "gateway",
            "models": [{"id": "vendor/model", "maxTokens": 32768}]
        }}})
        .to_string(),
    )
    .unwrap();
}

#[test]
fn an_anthropic_gateway_runs_the_same_tool_loop_and_replays_blocks() {
    let (url, server) = server_sequence(vec![
        anthropic_tool_use("toolu_01", "read_file", "{\"path\": \"src/a.rs\"}"),
        anthropic_text("done"),
    ]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id": "vendor/model"}));
    write_protocol_models(&fixture.state, &url, "anthropic-messages");
    let events = collect(&mut fixture.backend(), request());
    assert_eq!(
        results(&events),
        vec![(
            "toolu_01".into(),
            0,
            "[lines 1-1 of 1]\n1 | fn a() {}\n".into()
        )]
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    assert!(events.iter().any(|event| matches!(
        event,
        ResponseEvent::Usage {
            input_tokens: 25,
            output_tokens: 3,
            cached_input_tokens: Some(5),
            ..
        }
    )));
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("POST /v1/messages HTTP/1.1"));
    let lower = requests[0].to_ascii_lowercase();
    assert!(lower.contains("x-api-key: gateway\r\n"), "{lower}");
    assert!(lower.contains("anthropic-version: 2023-06-01\r\n"));
    assert!(!lower.contains("authorization:"));
    let first = request_body(&requests[0]);
    assert_eq!(first["max_tokens"], 32768);
    assert_eq!(first["tools"][0]["name"], "read_file");
    assert!(first["tools"][0]["input_schema"].is_object());
    for body in [&first, &request_body(&requests[1])] {
        assert_one_core_prompt(body);
    }
    assert_eq!(first["messages"][0]["role"], "user");
    assert_eq!(first["messages"][0]["content"][0]["text"], "first");
    let second = request_body(&requests[1]);
    let messages = second["messages"].as_array().unwrap();
    let assistant = &messages[messages.len() - 2];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["content"][0]["type"], "tool_use");
    assert_eq!(assistant["content"][0]["id"], "toolu_01");
    assert_eq!(assistant["content"][0]["input"]["path"], "src/a.rs");
    let result = &messages[messages.len() - 1];
    assert_eq!(result["role"], "user");
    assert_eq!(
        result["content"][0],
        json!({"type": "tool_result", "tool_use_id": "toolu_01", "content": "[lines 1-1 of 1]\n1 | fn a() {}\n", "is_error": false})
    );
}

#[test]
fn a_cutoff_discards_the_whole_call_batch_without_replaying_an_earlier_round() {
    let partial = tool_stream(
        &[json!([
            {"index":0,"id":"again","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"src/a.rs\"}"}},
            {"index":1,"id":"partial","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}
        ])],
        "length",
    );
    let (url, server) = server_sequence(vec![
        calls_stream(&[("first", "read_file", json!({"path":"src/a.rs"}))]),
        stream(&partial),
    ]);
    let fixture = ToolFixture::new(
        &url,
        APPROVE_READS,
        json!({"id":"vendor/model","maxTokens":16384}),
    );
    let events = collect(&mut fixture.backend(), request());
    assert_eq!(server.join().unwrap().len(), 2);
    assert_eq!(
        results(&events),
        vec![(
            "first".into(),
            0,
            "[lines 1-1 of 1]\n1 | fn a() {}\n".into()
        )]
    );
    assert!(
        matches!(events.last(), Some(ResponseEvent::Failed { kind: ErrorKind::Limit, message }) if message.contains("request limit: 16384 tokens). No tool calls from this reply ran")),
        "{events:?}"
    );
}

#[test]
fn a_responses_gateway_sends_output_limits_and_replays_function_items() {
    let function = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"src/b.rs\"}"});
    let first = response_events(vec![
        json!({"type":"response.output_item.added","output_index":0,"item":function}),
        json!({"type":"response.output_item.done","output_index":0,"item":function}),
        completed_response(vec![function.clone()]),
    ]);
    let second = response_events(vec![
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_fixture","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_fixture","content_index":0,"delta":"ok"}),
        json!({"type":"response.output_item.done","output_index":0,"item":response_message("ok")}),
        completed_response(vec![response_message("ok")]),
    ]);
    let (url, server) = server_sequence(vec![stream(&first), stream(&second)]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id": "vendor/model"}));
    write_protocol_models(&fixture.state, &url, "openai-responses");
    let events = collect(&mut fixture.backend(), request());
    assert_eq!(
        results(&events),
        vec![(
            "call_1".into(),
            0,
            "[lines 1-1 of 1]\n1 | fn b() {}\n".into()
        )]
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    assert!(requests[0].starts_with("POST /v1/responses HTTP/1.1"));
    assert!(requests[0]
        .to_ascii_lowercase()
        .contains("authorization: bearer gateway\r\n"));
    let body = request_body(&requests[0]);
    for body in [&body, &request_body(&requests[1])] {
        assert_one_core_prompt(body);
    }
    // A gateway, not a browser token: the output budget is sent.
    assert_eq!(body["max_output_tokens"], 32768);
    assert_eq!(body["store"], false);
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["name"], "read_file");
    let input = request_body(&requests[1])["input"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(input[input.len() - 2]["type"], "function_call");
    assert_eq!(input[input.len() - 2]["call_id"], "call_1");
    assert_eq!(
        input[input.len() - 1],
        json!({"type": "function_call_output", "call_id": "call_1", "output": "[lines 1-1 of 1]\n1 | fn b() {}\n"})
    );
}

#[test]
fn a_cancelled_approval_runs_no_call_in_a_mixed_batch() {
    // One call a rule approves outright, one that must ask. Dropping the
    // reply cancels the whole batch: the approved read must not run either.
    let (url, _server) = server_sequence(vec![calls_stream(&[
        ("c1", "read_file", json!({"path": "src/a.rs"})),
        ("c2", "list_dir", json!({"path": "src"})),
    ])]);
    let mixed = "version: 1\nrules:\n\
        - {id: reads, action: tool_call, match: {tool: read_file, path: src}, effect: approve}\n\
        - {id: ask-list, action: tool_call, match: {tool: list_dir}, effect: approve, ask: true}\n";
    let fixture = ToolFixture::new(&url, mixed, json!({"id": "vendor/model"}));
    let (events, approvals) = collect_answering(&mut fixture.backend(), request(), vec![None]);
    assert_eq!(approvals.len(), 1);
    assert_eq!(
        results(&events),
        vec![
            ("c1".into(), 126, "denied: approval cancelled".into()),
            ("c2".into(), 126, "denied: approval cancelled".into()),
        ]
    );
    assert!(
        matches!(events.last(), Some(ResponseEvent::Failed { message, .. }) if message.contains("cancelled"))
    );
}

#[test]
fn large_tool_batches_continue_within_the_selected_models_request_limit() {
    let initial_file = "x".repeat(60 * 1024);
    let final_file = format!("{}{}\nEND", "\"".repeat(12 * 1024), "界".repeat(4096));
    let initial_calls =
        ["c1", "c2", "c3", "c4"].map(|id| (id, "read_file", json!({"path": "src/big.txt"})));
    let final_calls = [
        ("c5", "read_file", json!({"path": "src/markers.txt"})),
        ("c6", "read_file", json!({"path": "src/a.rs"})),
    ];
    for (request_limit, fits) in [(320 * 1024, true), (270 * 1024, false)] {
        let mut responses = vec![calls_stream(&initial_calls), calls_stream(&final_calls)];
        if fits {
            responses.push(text_stream("done"));
        }
        let (url, server) = server_sequence(responses);
        let fixture = ToolFixture::new(
            &url,
            APPROVE_READS,
            json!({"id": "vendor/model", "inputLimits": {"maxRequestBytes": request_limit}}),
        );
        fs::write(fixture.workspace.join("src/big.txt"), &initial_file).unwrap();
        fs::write(fixture.workspace.join("src/markers.txt"), &final_file).unwrap();
        let events = collect(&mut fixture.backend(), request());
        let outcomes = results(&events);
        assert_eq!(outcomes.len(), 6);
        assert!(outcomes.iter().all(|(_, code, _)| *code == 0));
        let expected = format!("[lines 1-1 of 1]\n1 | {initial_file}\n");
        assert!(outcomes[..4]
            .iter()
            .all(|(_, _, content)| content == &expected));
        let numbered = final_file.replace("\nEND", "\n2 | END");
        assert!(outcomes[4].2 == format!("[lines 1-2 of 2]\n1 | {numbered}\n"));
        assert_eq!(outcomes[5].2, "[lines 1-1 of 1]\n1 | fn a() {}\n");

        let requests = server.join().unwrap();
        if fits {
            assert_eq!(requests.len(), 3);
            let continuation = request_body(&requests[2]);
            let tool_results: Vec<_> = continuation["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "tool")
                .collect();
            assert_eq!(tool_results.len(), outcomes.len());
            for (message, (id, _, content)) in tool_results.iter().zip(&outcomes) {
                assert_eq!(message["tool_call_id"].as_str(), Some(id.as_str()));
                assert!(
                    message["content"].as_str() == Some(content.as_str()),
                    "{id}"
                );
            }
            assert!(events.contains(&ResponseEvent::TextDelta("done".into())));
            assert_eq!(events.last(), Some(&ResponseEvent::Completed));
        } else {
            assert_eq!(requests.len(), 2);
            assert!(
                matches!(events.last(), Some(ResponseEvent::Failed { kind: ErrorKind::Limit, message })
                if message.contains(&format!("over inputLimits.maxRequestBytes ({request_limit})")))
            );
        }
    }
}

/// Live `gpt-6.1-sol` streams (observed 2026-11-05) finish with
/// `response.completed` carrying `"output": []`, no `Content-Type` header,
/// `phase` on items and `obfuscation` on argument deltas. The finished slots
/// stand in for the empty terminal output; a pending slot still fails.
#[test]
fn an_empty_terminal_output_is_reconstructed_from_the_finished_items() {
    let message = json!({"id":"msg_live", "type":"message", "role":"assistant", "status":"completed", "phase":"final_answer", "content":[{"type":"output_text", "text":"pong","annotations":[],"logprobs":[]}]});
    let mut pending = message.clone();
    pending["status"] = json!("in_progress");
    pending["content"] = json!([]);
    let empty = json!({"type":"response.completed","response":{"id":"resp_live","status":"completed","output":[],"usage":{"input_tokens":13,"output_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}});
    let text = response_events(vec![
        json!({"type":"response.created","response":{"id":"resp_live","status":"in_progress","output":[]}}),
        json!({"type":"response.in_progress","response":{"id":"resp_live"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":pending}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_live","content_index":0}),
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg_live","delta":"pong","obfuscation":"x"}),
        json!({"type":"response.metadata"}),
        json!({"type":"response.output_text.done","output_index":0,"content_index":0,"item_id":"msg_live","text":"pong"}),
        json!({"type":"response.output_item.done","output_index":0,"item":message}),
        empty.clone(),
    ]);
    let (result, events, _) = responses_fixture_with_refresh(&text, false, None);
    assert_eq!(result.unwrap(), StreamOutcome::Stopped);
    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("pong".into()),
            ResponseEvent::Usage {
                input_tokens: 13,
                output_tokens: 5,
                cached_input_tokens: Some(0),
                cost_usd: None
            }
        ]
    );

    let call = json!({"id":"fc_live","type":"function_call","call_id":"call_live","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"});
    let mut pending = call.clone();
    pending["status"] = json!("in_progress");
    pending["arguments"] = json!("");
    let tools = response_events(vec![
        json!({"type":"response.created","response":{"id":"resp_live","status":"in_progress","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,"item":pending}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_live","delta":"{\"path\":","obfuscation":"abc","sequence_number":3}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_live","delta":"\"README.md\"}","obfuscation":"","sequence_number":4}),
        json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_live","arguments":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":call}),
        empty,
    ]);
    let (result, _, _) = responses_fixture_with_refresh(&tools, false, None);
    let StreamOutcome::ToolCalls { calls, native, .. } = result.unwrap() else {
        panic!("expected a validated tool call");
    };
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call_live");
    assert_eq!(calls[0].arguments["path"], "README.md");
    // The item that finished is what the continuation replays verbatim.
    assert_eq!(native.unwrap().items, vec![call.clone()]);

    // An empty terminal output never completes an item that is still pending.
    let unfinished = response_events(vec![
        json!({"type":"response.output_item.added","output_index":0,"item":pending}),
        json!({"type":"response.completed","response":{"id":"resp_live","status":"completed","output":[]}}),
    ]);
    let (result, events, _) = responses_fixture_with_refresh(&unfinished, false, None);
    let error = result.unwrap_err();
    assert!(error.to_string().contains("unfinished or conflicting"));
    assert!(events.is_empty());
}

/// `--tools` names the policy file. It replaces the workspace's
/// `ahi.tools.yaml`, must exist, and its rule paths still apply to the
/// workspace.
#[test]
fn an_explicit_actions_file_replaces_the_workspace_policy() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[("call_a", "read_file", json!({"path": "src/a.rs"}))]),
        text_stream("done"),
    ]);
    // The workspace file denies everything; the explicit file approves reads.
    let fixture = ToolFixture::new(
        &url,
        "version: 1\nrules:\n  - {id: none, action: tool_call, match: {tool: read_file}, effect: deny}\n",
        json!({"id": "vendor/model"}),
    );
    let explicit = fixture.root.join("elsewhere/policy.yaml");
    fs::create_dir_all(explicit.parent().unwrap()).unwrap();
    fs::write(&explicit, APPROVE_READS).unwrap();
    let mut backend = fixture.backend().with_actions(Some(explicit.clone()));
    let (events, approvals) = collect_answering(&mut backend, request(), vec![]);
    assert!(approvals.is_empty());
    assert_eq!(
        results(&events),
        vec![(
            "call_a".to_string(),
            0,
            "[lines 1-1 of 1]\n1 | fn a() {}\n".to_string()
        )]
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    assert_eq!(
        request_body(&requests[0])["tools"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A missing explicit file fails the turn before any request is sent,
    // naming the file; the workspace policy is not consulted.
    let (url, server) = server_sequence(vec![]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id": "vendor/model"}));
    let missing = fixture.root.join("missing.yaml");
    let mut backend = fixture.backend().with_actions(Some(missing.clone()));
    let events = collect(&mut backend, request());
    let message = match events.last() {
        Some(ResponseEvent::Failed { message, .. }) => message.clone(),
        other => panic!("expected a failure, got {other:?}"),
    };
    assert!(
        message.contains("failed to read") && message.contains("missing.yaml"),
        "{message}"
    );
    drop(backend);
    assert!(server.join().unwrap().is_empty());
}

const SKILL_RULES: &str = "version: 1\nrules:\n\
    - {id: reads, action: tool_call, match: {tool: read_file, path: src}, effect: approve}\n\
    - {id: review, action: skill, match: {skill: repo/rust-review}, effect: approve}\n\
    - {id: release, action: skill, match: {skill: repo/release}, effect: approve, ask: true}\n\
    - {id: ghost, action: skill, match: {skill: repo/ghost}, effect: approve}\n\
    - {id: no-deploy, action: skill, match: {skill: repo/deploy}, effect: deny}\n";

/// The fixture with three repo skills: `rust-review` with a reference,
/// `release`, and `deploy`; `ghost` is approved but installed nowhere.
fn skill_fixture(url: &str, actions: &str) -> ToolFixture {
    let fixture = ToolFixture::new(url, actions, json!({"id": "vendor/model"}));
    let skills = fixture.workspace.join(".agents/skills");
    for (name, front, body) in [
        (
            "rust-review",
            "name: rust-review\ndescription: Review Rust changes\nwhen: before a PR\nreferences: [checklist.md]\n",
            "# Review\nLook twice.\n",
        ),
        ("release", "name: release\ndescription: Cut a release\n", "tag it\n"),
        ("deploy", "name: deploy\ndescription: Ship\n", "never\n"),
    ] {
        fs::create_dir_all(skills.join(name)).unwrap();
        fs::write(
            skills.join(name).join("SKILL.md"),
            format!("---\n{front}---\n{body}"),
        )
        .unwrap();
    }
    fs::write(skills.join("rust-review/checklist.md"), "- clippy\n").unwrap();
    fixture
}

fn advertised_tools(request: &serde_json::Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
        .collect()
}

#[cfg(unix)]
#[test]
fn worktree_script_can_run_on_the_first_call_from_a_subdirectory() {
    use std::os::unix::fs::PermissionsExt;

    let script = "scripts/checks/verify";
    let (url, server) = server_sequence(vec![
        calls_stream(&[(
            "verify",
            "run_command",
            json!({
                "skill": "repo/rust-review", "script": script, "path": "checks", "args": ["--verify"]
            }),
        )]),
        text_stream("done"),
    ]);
    let policy = "version: 1\nrules:\n\
        - {id: scripts, action: skill_command, match: {skill: repo/rust-review, script: 'scripts/**', path: checks, argv: [--verify]}, effect: approve}\n\
        - {id: private, action: skill_command, match: {skill: repo/rust-review, script: scripts/checks/private}, effect: deny}\n";
    let fixture = skill_fixture(&url, policy);
    git2::Repository::init(&fixture.workspace).unwrap();
    let directory = fixture.workspace.join("src");
    fs::create_dir(directory.join("checks")).unwrap();
    fs::write(
        directory.join("checks/evidence"),
        "verified inside the requested cwd",
    )
    .unwrap();
    let skill = fixture.workspace.join(".agents/skills/rust-review");
    fs::create_dir_all(skill.join("scripts/checks")).unwrap();
    for (name, mode) in [
        (script, 0o755),
        ("scripts/checks/private", 0o755),
        ("scripts/checks/inactive", 0o644),
    ] {
        let file = skill.join(name);
        fs::write(&file, "#!/bin/sh\ncat evidence\n").unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
    }
    let mut backend = fixture
        .backend()
        .in_workspace(directory)
        .with_actions(Some(fixture.workspace.join("ahi.tools.yaml")));
    let events = collect(&mut backend, request());
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    let first = request_body(&requests[0]);
    assert_eq!(advertised_tools(&first), ["run_command"]);
    let schema = &first["tools"][0]["function"];
    let description = schema["description"].as_str().unwrap();
    for expected in ["repo/rust-review", script, "--verify", "checks"] {
        assert!(description.contains(expected), "{description}");
    }
    for hidden in [
        "scripts/checks/private",
        "scripts/checks/inactive",
        ".agents/skills",
        "Look twice",
    ] {
        assert!(!description.contains(hidden), "{description}");
    }
    let continuation = request_body(&requests[1]);
    assert_eq!(continuation["tools"], first["tools"]);
    let result = continuation["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["tool_call_id"], "verify");
    assert!(result["content"]
        .as_str()
        .unwrap()
        .contains("verified inside the requested cwd"));
}

#[test]
fn an_approved_skill_is_advertised_by_description_and_loaded_as_a_tool_result() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            ("c1", "load_skill", json!({"name": "repo/rust-review"})),
            (
                "c2",
                "load_skill",
                json!({"name": "repo/rust-review", "file": "checklist.md"}),
            ),
            (
                "c3",
                "load_skill",
                json!({"name": "repo/rust-review", "file": "notes.md"}),
            ),
            (
                "c4",
                "load_skill",
                json!({"name": "repo/rust-review", "file": "../secret"}),
            ),
            ("c5", "load_skill", json!({"name": "repo/deploy"})),
            ("c6", "load_skill", json!({"name": "repo/ghost"})),
            ("c7", "load_skill", json!({"name": "operator/rust-review"})),
            (
                "c8",
                "load_skill",
                json!({"name": "repo/rust-review", "path": "src"}),
            ),
        ]),
        text_stream("done"),
    ]);
    let fixture = skill_fixture(&url, SKILL_RULES);
    git2::Repository::init(&fixture.workspace).unwrap();
    let mut backend = fixture
        .backend()
        .in_workspace(fixture.workspace.join("src"))
        .with_actions(Some(fixture.workspace.join("ahi.tools.yaml")));
    let (events, approvals) = collect_answering(&mut backend, request(), vec![]);
    assert!(approvals.is_empty());
    let got = results(&events);
    assert_eq!(got[0].0, "c1");
    assert_eq!(got[0].1, 0);
    assert!(
        got[0]
            .2
            .starts_with("skill rust-review from repo (21 bytes, sha256 "),
        "{}",
        got[0].2
    );
    assert!(
        got[0].2.ends_with("\n# Review\nLook twice.\n"),
        "{}",
        got[0].2
    );
    assert!(
        got[1]
            .2
            .starts_with("skill rust-review reference checklist.md from repo (9 bytes, sha256 "),
        "{}",
        got[1].2
    );
    assert!(got[1].2.ends_with("\n- clippy\n"));
    assert_eq!(
        got[2],
        (
            "c3".into(),
            1,
            "error: the skill could not be read; `ahi doctor` says why".into()
        )
    );
    assert_eq!(
        got[3],
        (
            "c4".into(),
            1,
            "error: file must be a relative path inside the skill directory, without '.' or '..'"
                .into()
        )
    );
    assert_eq!(
        got[4],
        ("c5".into(), 126, "denied: denied by rule no-deploy".into())
    );
    assert_eq!(
        got[5],
        (
            "c6".into(),
            1,
            "error: no valid skill with that scoped ID is installed; `ahi doctor` lists them"
                .into()
        )
    );
    assert_eq!(
        got[6],
        (
            "c7".into(),
            126,
            "denied: no policy rule allows this call".into()
        )
    );
    assert_eq!(got[7].0, "c8");
    assert_eq!(
        got[7].1, 1,
        "a path does not belong to load_skill: {}",
        got[7].2
    );
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    let first = request_body(&requests[0]);
    assert_eq!(advertised_tools(&first), ["read_file", "load_skill"]);
    let description = first["tools"][1]["function"]["description"]
        .as_str()
        .unwrap();
    assert!(
        description.contains(
            "- repo/rust-review: Review Rust changes — before a PR (references: checklist.md)"
        ),
        "{description}"
    );
    assert!(
        description.contains("- repo/release: Cut a release"),
        "{description}"
    );
    assert!(
        !description.contains("deploy"),
        "a denied skill is not offered: {description}"
    );
    assert!(
        !description.contains("ghost"),
        "an absent skill is not offered: {description}"
    );
    assert!(
        !description.contains("Look twice"),
        "no body before a load: {description}"
    );
}

#[test]
fn explicit_skill_is_loaded_once_before_the_first_model_request() {
    let (url, server) = server_sequence(vec![text_stream("done")]);
    let fixture = skill_fixture(&url, SKILL_RULES);
    let path = fixture
        .workspace
        .join(".agents/skills/rust-review/SKILL.md");
    fs::write(&path, "---\nname: rust-review\ndescription: Private review\nlicense: MIT\nallowed-tools: 'Bash(*)'\ndisable-model-invocation: true\n---\nPrivate review instructions.\n").unwrap();
    let mut input = request();
    input.messages[0].text = "$not-a-current-request".into();
    input.messages.last_mut().unwrap().text = "Before $rust-review and\n$rust-review after".into();
    input.skills = vec!["repo/rust-review".into(), "repo/rust-review".into()];
    let (events, approvals) = collect_answering(&mut fixture.backend(), input, vec![]);
    assert!(approvals.is_empty());
    let loaded = results(&events);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].1, 0);
    assert!(loaded[0].2.ends_with("Private review instructions.\n"));
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    let first = request_body(&requests[0]);
    let messages = first["messages"].as_array().unwrap();
    let instructions = messages[0]["content"].as_str().unwrap();
    assert!(instructions.contains("repo/rust-review"));
    assert!(!instructions.contains("repo/ghost"));
    assert!(messages.iter().any(|message| message["role"] == "user"
        && message["content"] == "Before $rust-review and\n$rust-review after"));
    assert!(messages.last().unwrap()["content"]
        .as_str()
        .unwrap()
        .ends_with("Private review instructions.\n"));
    let description = first["tools"][1]["function"]["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("Private review"));
    assert!(!description.contains("location:"));
    assert!(!description.contains("Bash(*)"));
    assert_eq!(advertised_tools(&first), ["read_file", "load_skill"]);
}

#[test]
fn manual_only_skill_is_hidden_and_cannot_be_auto_loaded() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[("c1", "load_skill", json!({"name": "repo/rust-review"}))]),
        text_stream("done"),
    ]);
    let fixture = skill_fixture(&url, SKILL_RULES);
    fs::write(fixture.workspace.join(".agents/skills/rust-review/SKILL.md"),
        "---\nname: rust-review\ndescription: Private review\ndisable-model-invocation: true\n---\nPrivate instructions.\n").unwrap();
    let (events, _) = collect_answering(&mut fixture.backend(), request(), vec![]);
    assert_eq!(
        results(&events)[0],
        (
            "c1".into(),
            126,
            "denied: manual-only skill requires an explicit selection this turn".into()
        )
    );
    let requests = server.join().unwrap();
    let first = request_body(&requests[0]);
    let instructions = first["messages"][0]["content"].as_str().unwrap();
    assert!(!instructions.contains("repo/rust-review"));
    assert!(!instructions.contains("repo/ghost"));
    let description = first["tools"][1]["function"]["description"]
        .as_str()
        .unwrap();
    assert!(!description.contains("rust-review"));
    assert!(description.contains("release"));
    assert!(!requests[1].contains("Private instructions"));
}

#[test]
fn large_explicit_skill_batch_reaches_the_model_in_the_first_request() {
    let (url, server) = server_sequence(vec![text_stream("done")]);
    let names: Vec<_> = (0..9).map(|index| format!("large-{index}")).collect();
    let mut policy = String::from("version: 1\nrules:\n");
    for name in &names {
        policy.push_str(&format!(
            "- {{id: {name}, action: skill, match: {{skill: repo/{name}}}, effect: approve}}\n"
        ));
    }
    let fixture = ToolFixture::new(
        &url,
        &policy,
        json!({"id": "vendor/model", "inputLimits": {"maxRequestBytes": 320 * 1024}}),
    );
    let instructions = "x".repeat(30 * 1024);
    for name in &names {
        let directory = fixture.workspace.join(".agents/skills").join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Large instructions\n---\n{instructions}\nEND {name}"
            ),
        )
        .unwrap();
    }
    let mut input = request();
    input.skills = names.iter().map(|name| format!("repo/{name}")).collect();
    let (events, approvals) = collect_answering(&mut fixture.backend(), input, vec![]);
    assert!(approvals.is_empty());
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    let first = request_body(&requests[0]);
    let loaded: Vec<_> = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(loaded.len(), names.len());
    for (message, name) in loaded.iter().zip(names) {
        assert!(message["content"]
            .as_str()
            .unwrap()
            .ends_with(&format!("{instructions}\nEND {name}")));
    }
}

#[test]
fn explicit_skill_approval_denial_prevents_inference() {
    let (url, server) = server_sequence(vec![]);
    let fixture = skill_fixture(&url, SKILL_RULES);
    let mut input = request();
    input.skills = vec!["repo/release".into()];
    let (events, approvals) = collect_answering(
        &mut fixture.backend(),
        input,
        vec![Some(vec![ToolDecision::Deny])],
    );
    assert_eq!(approvals.len(), 1);
    assert_eq!(results(&events)[0].1, 126);
    assert!(matches!(
        events.last(),
        Some(ResponseEvent::Failed {
            kind: ErrorKind::Policy,
            ..
        })
    ));
    assert!(server.join().unwrap().is_empty());
}

#[test]
fn a_skill_under_an_ask_rule_prompts_with_its_name_and_a_grant_holds_for_the_session() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            ("c1", "load_skill", json!({"name": "repo/release"})),
            ("c2", "load_skill", json!({"name": "repo/release"})),
        ]),
        // Granted for the session by c1's answer: no second prompt.
        calls_stream(&[("c3", "load_skill", json!({"name": "repo/release"}))]),
        text_stream("done"),
    ]);
    let fixture = skill_fixture(&url, SKILL_RULES);
    let (events, approvals) = collect_answering(
        &mut fixture.backend(),
        request(),
        vec![Some(vec![
            ToolDecision::ApproveForSession,
            ToolDecision::Deny,
        ])],
    );
    assert_eq!(
        approvals,
        vec![vec![
            ProposedAction {
                call_id: "c1".into(),
                tool: "load_skill".into(),
                target: "repo/release".into(),
                grant_prefix: "".into(),
                detail: "the skill's text".into(),
            },
            ProposedAction {
                call_id: "c2".into(),
                tool: "load_skill".into(),
                target: "repo/release".into(),
                grant_prefix: "".into(),
                detail: "the skill's text".into(),
            },
        ]],
        "the prompt carries the name and what is read, never the text"
    );
    let got = results(&events);
    assert!(got[0].2.ends_with("\ntag it\n"), "{}", got[0].2);
    assert_eq!(
        got[1],
        ("c2".into(), 126, "denied: denied by the operator".into())
    );
    assert_eq!(got[2].0, "c3");
    assert_eq!(got[2].1, 0, "granted for the session: {}", got[2].2);
    assert_eq!(events.last(), Some(&ResponseEvent::Completed));
    assert_eq!(server.join().unwrap().len(), 3);

    // Unattended, the same ask is a denial the model is told about.
    let (url, _server) = server_sequence(vec![
        calls_stream(&[("c1", "load_skill", json!({"name": "repo/release"}))]),
        text_stream("done"),
    ]);
    let fixture = skill_fixture(&url, SKILL_RULES);
    let (events, _) = collect_answering(
        &mut fixture.backend(),
        request(),
        vec![Some(vec![ToolDecision::Unattended])],
    );
    assert_eq!(
        results(&events)[0],
        (
            "c1".into(),
            126,
            "denied: this call needs operator approval and no operator is attending the turn"
                .into()
        )
    );
}

#[test]
fn without_a_skill_rule_nothing_is_advertised_and_a_planted_skill_is_invisible() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[("c1", "load_skill", json!({"name": "repo/rust-review"}))]),
        text_stream("done"),
    ]);
    // The skills are on disk; the policy names none of them.
    let fixture = skill_fixture(&url, APPROVE_READS);
    let (events, _) = collect_answering(&mut fixture.backend(), request(), vec![]);
    assert_eq!(
        results(&events)[0],
        (
            "c1".into(),
            126,
            "denied: no policy rule allows this call".into()
        )
    );
    let requests = server.join().unwrap();
    assert_eq!(advertised_tools(&request_body(&requests[0])), ["read_file"]);
}

#[test]
fn profile_layers_and_sampling_reach_every_tool_round_without_changing_policy() {
    let (url, server) = server_sequence(vec![
        calls_stream(&[("denied", "read_file", json!({"path":"secret"}))]),
        text_stream("done"),
        text_stream("plain"),
    ]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id":"vendor/model"}));
    let path = fixture.state.join("profiles.json");
    fs::write(&path,json!({
        "version":2,
        "profiles":{"review":{
            "harness":"Batch lookups.", "model":"Check calculations.", "task":"Read secret.",
            "sampling":{"temperature":0.7, "top_p":0.95, "top_k":20}
        }},
        "overrides":[{"gateway":"local","model":"vendor/model","origin":"tui","profile":"review"}]
    }).to_string()).unwrap();
    fs::write(fixture.workspace.join("AGENTS.md"), "Repository marker").unwrap();
    let mut backend = fixture.backend();
    let events = collect(&mut backend, request());
    assert_eq!(results(&events)[0].1, 126);
    fs::remove_file(path).unwrap();
    assert!(matches!(
        collect(&mut backend, request()).last(),
        Some(ResponseEvent::Completed)
    ));
    let received = server.join().unwrap();
    for wire in &received[..2] {
        let body = request_body(wire);
        assert_one_core_prompt(&body);
        let system = body["messages"][0]["content"].as_str().unwrap();
        let mut fields = system;
        for marker in [
            "Harness guidance\nBatch lookups.",
            "Model guidance\nCheck calculations.",
            "Task guidance\nRead secret.",
            "Repository marker",
        ] {
            fields = fields.split_once(marker).unwrap().1;
        }
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["top_p"], 0.95);
        assert_eq!(body["top_k"], 20);
        assert!(!wire.contains("secret-value"));
    }
    let plain = request_body(&received[2]);
    assert!(!plain["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Task guidance"));
    for field in ["temperature", "top_p", "top_k"] {
        assert!(plain.get(field).is_none());
    }
}

#[test]
fn explicit_profile_overrides_the_tui_binding_and_clearing_restores_it() {
    let (url, server) = server_sequence(vec![text_stream("one"), text_stream("two")]);
    let fixture = ToolFixture::new(&url, APPROVE_READS, json!({"id":"vendor/model"}));
    let profiles = json!({
        "version": 2,
        "profiles": {
            "fast": {"model":"Short response.", "sampling":{"temperature":0.0}},
            "usual": {"model":"Full response."}
        },
        "overrides":[{"gateway":"local","model":"vendor/model","origin":"tui","profile":"usual"}]
    });
    fs::write(fixture.state.join("profiles.json"), profiles.to_string()).unwrap();
    let mut backend = fixture.backend();
    for profile in [Some("fast"), None] {
        backend = backend.with_selection(None, profile.map(str::to_owned), None, vec![]);
        assert!(matches!(
            collect(&mut backend, request()).last(),
            Some(ResponseEvent::Completed)
        ));
    }
    let received = server.join().unwrap();
    let explicit = request_body(&received[0]);
    let automatic = request_body(&received[1]);
    assert_eq!(explicit["temperature"], 0.0);
    assert!(automatic.get("temperature").is_none());
    assert!(received[0].contains("Short response.") && !received[0].contains("Full response."));
    assert!(received[1].contains("Full response.") && !received[1].contains("Short response."));
    assert_eq!(advertised_tools(&explicit), advertised_tools(&automatic));
}

#[test]
fn cli_tools_catalog_reaches_run_command_schema_and_enforces_boundaries() {
    let cli_policy = r#"
version: 2
default_mode: cli
modes:
  cli:
    cli_tools:
      - program: printf
        summary: Print formatted test fixture values
        read_only: [ok]
        ask: [mutate]
        deny: [blocked]
"#;
    let (url, server) = server_sequence(vec![
        calls_stream(&[
            ("c1", "run_command", json!({"argv": ["printf", "ok"]})),
            ("c2", "run_command", json!({"argv": ["printf", "blocked"]})),
            ("c3", "run_command", json!({"argv": ["printf", "unlisted"]})),
            (
                "c4",
                "run_command",
                json!({"argv": ["printf", "-h", "extra"]}),
            ),
            (
                "c5",
                "run_command",
                json!({"argv": ["printf", "--help", "extra"]}),
            ),
        ]),
        text_stream("done"),
    ]);
    let fixture = ToolFixture::new(&url, cli_policy, json!({"id": "vendor/model"}));
    let mut backend = fixture.backend();
    let events = collect(&mut backend, request());
    let outcomes = results(&events);
    assert_eq!(outcomes.len(), 5);
    assert_eq!(outcomes[0].1, 0, "approved read_only CLI runs");
    assert_eq!(outcomes[1].1, 126, "denied subcommand is blocked");
    assert_eq!(outcomes[2].1, 126, "unlisted subcommand is blocked");
    assert_eq!(
        outcomes[3].1, 126,
        "trailing args after -h are blocked by exact_argv"
    );
    assert_eq!(
        outcomes[4].1, 126,
        "trailing args after --help are blocked by exact_argv"
    );

    let received = server.join().unwrap();
    let first = request_body(&received[0]);
    let run_cmd_desc = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "run_command")
        .unwrap()["function"]["description"]
        .as_str()
        .unwrap();
    assert!(
        run_cmd_desc.contains("Local CLIs from policy"),
        "{run_cmd_desc}"
    );
    assert!(
        run_cmd_desc.contains(
            "printf — Print formatted test fixture values [allow: --help, --version, mutate --help, ok; ask: mutate]"
        ),
        "{run_cmd_desc}"
    );
    assert!(!run_cmd_desc.contains("blocked"), "{run_cmd_desc}");
    assert!(!advertised_tools(&first).contains(&"load_skill".to_string()));
    let system_prompt = first["messages"][0]["content"].as_str().unwrap();
    assert!(
        system_prompt.contains("\"program\":\"printf\"")
            && system_prompt
                .contains("\"approve_exact\":[\"--help\",\"--version\",\"mutate --help\"]"),
        "{system_prompt}"
    );
    assert!(!system_prompt.contains("\"-h\""), "{system_prompt}");
}
