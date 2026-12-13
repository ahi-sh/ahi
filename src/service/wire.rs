//! The wire form of the service: one JSON object per line, in either
//! direction, over any byte stream.
//!
//! A request is `{"id": n, "method": "...", "params": {...}}` and gets one
//! answer, `{"id": n, "result": ...}` or `{"id": n, "error": {"kind",
//! "message"}}`. Once a connection has subscribed to a session, the
//! session's events arrive on the same stream as objects with an `"event"`
//! key and no `id`. This is the shape herdr-core uses for its own cores, and
//! it survives a stdio bridge (`ahi connect`, `ssh host ahi connect`) because
//! every message is a line.

// Without a Unix socket nothing on this platform speaks the wire form yet;
// the in-process client still goes through `dispatch`.
#![cfg_attr(not(unix), allow(dead_code))]

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use serde_json::{json, Value};

use super::{Event, Service, ServiceError, ServiceResult, Submitted, TurnRequest};
use crate::agent::Origin;

/// Compatibility of the session wire, independent of the ahi release. Bump
/// for incompatible message or required behavior changes in either direction;
/// use health capabilities for optional features instead.
pub(crate) const PROTOCOL_VERSION: u64 = 1;

/// The longest turn the wire accepts, the same bound `delegate` puts on a
/// worker. Longer is a client that should split its work.
pub(crate) const MAX_TIMEOUT_SECS: u64 = 3600;
/// The longest `client` name written into a result document.
pub(crate) const MAX_CLIENT_LEN: usize = 64;
/// The longest line either side accepts. A peer that sends more is cut off:
/// the server answers `usage` and closes, the client drops the connection.
pub(crate) const MAX_LINE: usize = 2 * 1024 * 1024;
/// The longest error message a client keeps from a peer's refusal or a
/// worker's result document.
pub(crate) const MAX_ERROR_LEN: usize = 4 * 1024;

/// A client's message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Request {
    #[serde(default)]
    pub(crate) id: Value,
    pub(crate) method: String,
    #[serde(default = "empty_object")]
    pub(crate) params: Value,
}

fn empty_object() -> Value {
    json!({})
}

impl Request {
    pub(crate) fn parse(line: &str) -> Result<Self, String> {
        serde_json::from_str(line).map_err(|err| format!("invalid request JSON: {err}"))
    }

    pub(crate) fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("Request serializes to JSON")
    }
}

/// The server's answer to one request.
pub(crate) fn response(id: &Value, result: ServiceResult<Value>) -> Value {
    match result {
        Ok(result) => json!({"id": id, "result": result}),
        Err(err) => json!({"id": id, "error": {"kind": err.kind, "message": err.message}}),
    }
}

impl Event {
    pub(crate) fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("Event serializes to JSON")
    }

    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        serde_json::from_value(value.clone()).ok()
    }
}

/// Decode `turn.submit` params. `origin` names the front end that asked
/// (`exec`, `tui`, or `serve` for anything else), for the record and the
/// audit log.
pub(crate) fn turn_request(params: &Value) -> ServiceResult<TurnRequest> {
    let text = |key: &str| params[key].as_str().map(str::to_string);
    let origin = Origin::from_wire(params["origin"].as_str());
    let prompt = text("prompt").ok_or_else(|| usage("turn.submit needs a prompt"))?;
    if prompt.trim().is_empty() {
        return Err(usage("the prompt is empty"));
    }
    // Everything else is bounded here, once, for every caller: a run id
    // names a thread and an ask id and is written into the record; a timeout
    // is added to an `Instant`, which panics past the horizon; the client
    // name is written into every result document.
    let run_id = text("run_id");
    if run_id
        .as_deref()
        .is_some_and(|id| !crate::session::valid_run_id(id))
    {
        return Err(usage("run_id is 1 to 64 letters, digits, `-`, or `_`"));
    }
    let prompt_sha256 = text("prompt_sha256");
    if prompt_sha256
        .as_deref()
        .is_some_and(|digest| digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(usage("prompt_sha256 is 64 hex digits"));
    }
    let timeout = match params.get("timeout") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let seconds = value
                .as_u64()
                .filter(|&seconds| (1..=MAX_TIMEOUT_SECS).contains(&seconds))
                .ok_or_else(|| {
                    usage(&format!(
                        "timeout is whole seconds, 1 to {MAX_TIMEOUT_SECS}"
                    ))
                })?;
            Some(Duration::from_secs(seconds))
        }
    };
    let client = text("client").unwrap_or_default();
    if client.len() > MAX_CLIENT_LEN || client.chars().any(char::is_control) {
        return Err(usage(&format!(
            "client is at most {MAX_CLIENT_LEN} bytes of printable text"
        )));
    }
    let skills = match params.get("skills") {
        None => Vec::new(),
        Some(value) => {
            let ids = value
                .as_array()
                .ok_or_else(|| usage("skills must be an array of qualified IDs"))?;
            if ids.len() > crate::skills::MAX_SKILLS {
                return Err(usage("too many explicit skill requests"));
            }
            ids.iter()
                .map(|id| {
                    let id = id
                        .as_str()
                        .ok_or_else(|| usage("skill ID must be a string"))?;
                    crate::skills::parse_id(id).map_err(|reason| usage(&reason))
                })
                .collect::<ServiceResult<Vec<_>>>()?
        }
    };
    let mode = params
        .get("mode")
        .map(|value| {
            let name = value
                .as_str()
                .filter(|name| crate::util::rule_id::valid_rule_id(name))
                .ok_or_else(|| usage("mode must be a valid built-in or workspace mode name"))?;
            serde_json::from_value(serde_json::Value::String(name.into()))
                .map_err(|_| usage("invalid execution mode"))
        })
        .transpose()?
        .unwrap_or_default();
    Ok(TurnRequest {
        mode,
        prompt,
        skills,
        run_id,
        prompt_sha256,
        workdir: text("workdir").map(PathBuf::from),
        tools: text("tools").map(PathBuf::from),
        timeout,
        thinking: text("thinking"),
        unattended: params["unattended"].as_bool().unwrap_or(false),
        origin,
        client,
    })
}

/// Old services ignore unknown turn fields. Fail before submitting a turn
/// if a service may drop the operator's selections.
pub(crate) fn require_skill_selection(health: &Value) -> ServiceResult<()> {
    if health["scoped_skill_selection"] == true {
        Ok(())
    } else {
        Err(ServiceError {
            kind: "config",
            message: "the session service does not support scoped skill selection; upgrade or restart it before retrying".into(),
        })
    }
}

/// Full Access is a distinct service capability, separate from execution
/// modes: a service that lacks it must never receive a `full-access` turn.
pub(crate) fn require_full_access(health: &Value) -> ServiceResult<()> {
    if health["full_access"] == true {
        Ok(())
    } else {
        Err(ServiceError {
            kind: "config",
            message: "the session service does not support Full Access; upgrade or restart it, or choose Trusted".into(),
        })
    }
}

/// Encode a `TurnRequest` as `turn.submit` params.
pub(crate) fn turn_params(session: &str, request: &TurnRequest) -> Value {
    json!({
        "session": session,
        "prompt": request.prompt,
        "mode": request.mode,
        "skills": request.skills,
        "run_id": request.run_id,
        "prompt_sha256": request.prompt_sha256,
        "workdir": request.workdir.as_ref().map(|path| path.display().to_string()),
        "tools": request.tools.as_ref().map(|path| path.display().to_string()),
        "timeout": request.timeout.map(|timeout| timeout.as_secs()),
        "thinking": request.thinking,
        "unattended": request.unattended,
        "origin": request.origin.as_str(),
        "client": request.client,
    })
}

fn usage(message: &str) -> ServiceError {
    ServiceError {
        kind: "usage",
        message: message.to_string(),
    }
}

fn session_param(params: &Value) -> ServiceResult<&str> {
    params["session"]
        .as_str()
        .ok_or_else(|| usage("this method needs a session id"))
}

/// Answer one request. `subscribe` is called when the connection asks to
/// follow a session: the connection owns the receiver from then on.
pub(crate) fn dispatch(
    service: &Service,
    request: &Request,
    subscribe: &mut dyn FnMut(&str, Receiver<Event>),
) -> ServiceResult<Value> {
    let params = &request.params;
    match request.method.as_str() {
        "health" => Ok(json!({
            "version": crate::VERSION,
            "protocol_version": PROTOCOL_VERSION,
            "store": service.store_dir().display().to_string(),
            "open_turns": service.open_turns(),
            "scoped_skill_selection": true,
            "execution_modes": true,
            "full_access": true,
        })),
        "session.list" => Ok(Value::Array(service.list_sessions()?)),
        "session.create" => {
            let text = |key: &str| params[key].as_str();
            let header = service.create_session(
                text("cwd").map(std::path::Path::new),
                text("gateway"),
                text("model"),
                text("thinking").unwrap_or("off"),
            )?;
            Ok(header.to_json())
        }
        "session.get" => service.session_info(session_param(params)?),
        "session.tasks" => Ok(Value::Array(service.session_tasks(session_param(params)?)?)),
        "task.cancel" => {
            let selector = params["task_id"]
                .as_str()
                .or_else(|| params["selector"].as_str())
                .ok_or_else(|| usage("task.cancel needs a task_id or selector"))?;
            service.cancel_task(session_param(params)?, selector)
        }
        "session.entries" => Ok(Value::Array(service.entries(
            session_param(params)?,
            params["after"].as_u64().unwrap_or(0),
            params["branch"].as_u64(),
        )?)),
        "session.subscribe" => {
            let session = session_param(params)?;
            if let Some(run_id) = params["attach_run_id"].as_str() {
                let (receiver, reply) = service.subscribe_attach(session, run_id)?;
                subscribe(session, receiver);
                Ok(reply)
            } else {
                let receiver = service.subscribe(session, params["after"].as_u64().unwrap_or(0))?;
                subscribe(session, receiver);
                Ok(json!({}))
            }
        }
        "session.settings" => {
            let gateway_model = match (params["gateway"].as_str(), params["model"].as_str()) {
                (Some(gateway), Some(model)) => Some((gateway, model)),
                (None, None) => None,
                _ => return Err(usage("gateway and model go together")),
            };
            let settings = service.settings(
                session_param(params)?,
                gateway_model,
                params["thinking"].as_str(),
            )?;
            Ok(json!({
                "gateway": settings.gateway, "model": settings.model, "thinking": settings.thinking
            }))
        }
        "turn.submit" => {
            let session = session_param(params)?;
            let turn = turn_request(params)?;
            Ok(match service.submit(session, turn)? {
                Submitted::Running { run_id } => json!({"run_id": run_id, "status": "running"}),
                Submitted::Replayed(doc) => doc,
            })
        }
        "turn.get" => {
            let run_id = params["run_id"]
                .as_str()
                .ok_or_else(|| usage("turn.get needs a run_id"))?;
            Ok(service
                .turn(session_param(params)?, run_id)?
                .unwrap_or_else(|| json!({"run_id": run_id, "status": "running"})))
        }
        "turn.cancel" => {
            let run_id = params["run_id"]
                .as_str()
                .ok_or_else(|| usage("turn.cancel needs a run_id"))?;
            service.cancel(session_param(params)?, run_id)?;
            Ok(json!({}))
        }
        "ask.answer" => {
            let ask_id = params["ask_id"]
                .as_str()
                .ok_or_else(|| usage("ask.answer needs an ask_id"))?;
            let allow: Vec<bool> = params["allow"]
                .as_array()
                .ok_or_else(|| usage("ask.answer needs `allow`, one boolean per call"))?
                .iter()
                .map(|value| value.as_bool().unwrap_or(false))
                .collect();
            service.answer(session_param(params)?, ask_id, &allow)?;
            Ok(json!({}))
        }
        other => Err(ServiceError {
            kind: "not_found",
            message: format!("unknown method `{other}`"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(extra: Value) -> ServiceResult<TurnRequest> {
        let mut params = json!({"session": "s", "prompt": "hello"});
        for (key, value) in extra.as_object().into_iter().flatten() {
            params[key] = value.clone();
        }
        turn_request(&params)
    }

    #[test]
    fn a_lagged_event_round_trips() {
        let event = Event::Lagged {
            session: "s1".into(),
        };
        let json = event.to_json();
        assert_eq!(json, json!({"event": "lagged", "session": "s1"}));
        assert!(
            matches!(Event::from_json(&json), Some(Event::Lagged { session }) if session == "s1")
        );
        assert!(Event::from_json(&json!({"event": "lagged"})).is_none());
    }

    #[test]
    fn turn_keeps_scoped_skill_selection_separate_from_prompt() {
        let turn =
            request(json!({"prompt": "echo $PATH", "skills": ["operator/review", "repo/review"]}))
                .unwrap();
        let round_trip = turn_request(&turn_params("s", &turn)).unwrap();
        assert_eq!(round_trip.prompt, "echo $PATH");
        assert_eq!(round_trip.skills, ["operator/review", "repo/review"]);
        for bad in [
            json!("repo/review"),
            json!(["review"]),
            json!(["repo/a/b"]),
            json!([1]),
        ] {
            assert_eq!(request(json!({"skills": bad})).unwrap_err().kind, "usage");
        }
    }

    #[test]
    fn turn_params_are_bounded_once_for_every_caller() {
        let plain = request(json!({})).unwrap();
        assert_eq!(plain.timeout, None);
        assert_eq!(plain.client, "");
        assert_eq!(plain.mode, crate::tool_policy::ExecutionMode::Policy);
        let selected = request(json!({"mode":"read-only"})).unwrap();
        assert_eq!(turn_params("s", &selected)["mode"], "plan");
        let trusted = request(json!({"mode":"read-write"})).unwrap();
        assert_eq!(turn_params("s", &trusted)["mode"], "trusted");
        let full = request(json!({"mode":"full-access"})).unwrap();
        assert_eq!(full.mode, crate::tool_policy::ExecutionMode::FullAccess);
        assert_eq!(turn_params("s", &full)["mode"], "full-access");
        assert!(require_full_access(&json!({"execution_modes": true})).is_err());
        assert!(require_full_access(&json!({"full_access": true})).is_ok());
        assert_eq!(
            request(json!({"mode":"../invalid"})).unwrap_err().kind,
            "usage"
        );
        assert_eq!(
            request(json!({"timeout": 3600})).unwrap().timeout,
            Some(Duration::from_secs(3600))
        );
        for bad in [
            json!(0),
            json!(3601),
            json!(u64::MAX),
            json!(-1),
            json!("5"),
            json!(1.5),
        ] {
            let err = request(json!({"timeout": bad})).unwrap_err();
            assert_eq!(err.kind, "usage", "{bad}");
            assert!(err.message.contains("timeout"), "{bad}: {}", err.message);
        }
        assert!(request(json!({"run_id": "run-1_a"})).is_ok());
        for bad in ["", "a b", "x/y", &"r".repeat(65), "ünïcode"] {
            assert_eq!(
                request(json!({"run_id": bad})).unwrap_err().kind,
                "usage",
                "{bad}"
            );
        }
        assert!(request(json!({"prompt_sha256": "a".repeat(64)})).is_ok());
        assert_eq!(
            request(json!({"prompt_sha256": "abc"})).unwrap_err().kind,
            "usage"
        );
        assert!(request(json!({"client": "ahi exec"})).is_ok());
        assert_eq!(
            request(json!({"client": "x".repeat(65)})).unwrap_err().kind,
            "usage"
        );
        assert_eq!(
            request(json!({"client": "line\nbreak"})).unwrap_err().kind,
            "usage"
        );
        assert_eq!(request(json!({"prompt": "  "})).unwrap_err().kind, "usage");
    }

    #[test]
    fn wire_event_and_request_variants_round_trip_exact_contract() {
        let cases = vec![
            (
                "command_stdout",
                Event::CommandStdout {
                    session: "s1".into(),
                    run_id: "r1".into(),
                    call_id: "c1".into(),
                    bytes: b"hello".to_vec(),
                },
            ),
            (
                "entry",
                Event::Entry {
                    session: "s1".into(),
                    entry: json!({"seq": 1}),
                },
            ),
            (
                "text",
                Event::Text {
                    session: "s1".into(),
                    run_id: "r1".into(),
                    delta: "hi".into(),
                },
            ),
            (
                "ask",
                Event::Ask {
                    session: "s1".into(),
                    run_id: "r1".into(),
                    ask_id: "a1".into(),
                    calls: vec![json!({"tool": "write_file"})],
                },
            ),
            (
                "turn",
                Event::Turn {
                    session: "s1".into(),
                    run_id: "r1".into(),
                    status: crate::session::Status::Ok,
                    result: json!({"status": "ok"}),
                },
            ),
            (
                "turn",
                Event::Turn {
                    session: "s1".into(),
                    run_id: "r2".into(),
                    status: crate::session::Status::Timeout,
                    result: json!({"status": "timeout"}),
                },
            ),
            ("keepalive", Event::Keepalive),
            (
                "lagged",
                Event::Lagged {
                    session: "s1".into(),
                },
            ),
        ];

        for (expected_tag, event) in cases {
            let encoded = event.to_json();
            assert_eq!(encoded["event"], expected_tag);
            let decoded = Event::from_json(&encoded).expect("wire event decodes");
            assert_eq!(decoded, event);
        }

        let req = Request {
            id: json!(7),
            method: "turn.submit".into(),
            params: json!({"session": "s1", "prompt": "hi"}),
        };
        let reparsed = Request::parse(&req.to_json().to_string()).expect("request round-trips");
        assert_eq!(reparsed, req);
        assert!(Request::parse(r#"{"id":1}"#).is_err());
    }
}
