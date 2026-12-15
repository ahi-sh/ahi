//! Explicit socket and stdio transports for exec.
use super::*;
use crate::service::{client::Client, wire, Event};
use serde_json::json;

pub(super) fn execute(
    state: &Directories,
    options: &Options,
    selection: &Selection,
    workdir: &Path,
    request: TurnRequest,
) -> Outcome<Value> {
    let attended = !request.unattended;
    let progress = options.headless || options.verbose;
    let timeout = request
        .timeout
        .unwrap_or(Duration::from_secs(DEFAULT_TIMEOUT_SECS));
    let (mut client, initial_health) = match &options.via {
        Some(command) => {
            let argv = crate::service::via::split(command).map_err(usage)?;
            let client = Client::via(&argv).map_err(refusal)?;
            (client, None)
        }
        None => {
            let path = options
                .socket
                .as_deref()
                .ok_or_else(|| usage("missing --socket"))?;
            let mut client = Client::listening(state, path).map_err(refusal)?;
            let health = client.call("health", json!({})).map_err(refusal)?;
            crate::serve::check_protocol(&health, path)
                .map_err(|err| (Exit::Config, err.to_string()))?;
            (client, Some(health))
        }
    };
    if !options.skills.is_empty() {
        let health = match initial_health {
            Some(health) => Ok(health),
            None => client.call("health", json!({})),
        };
        health
            .and_then(|health| wire::require_skill_selection(&health))
            .map_err(refusal)?;
    }
    if options.verbose {
        if let Some(path) = client.socket() {
            eprintln!("using the server on {}", path.display());
        }
    }
    // A refusal from a bridge is explained by what the connect command said.
    let mut call = |method: &str, params: Value| -> Outcome<Value> {
        client.call(method, params).map_err(|err| {
            let said = client.via_stderr();
            let message = if err.kind == "session" && !said.is_empty() {
                format!("{}; the connect command said: {said}", err.message)
            } else {
                err.message
            };
            (Exit::for_kind(err.kind), message)
        })
    };
    let (session, tip) = match &options.session {
        Some(id) => {
            let info = call("session.get", json!({"session": id}))?;
            let settings = &info["settings"];
            if settings["gateway"] != selection.gateway || settings["model"] != selection.model {
                return Err((
                    Exit::Session,
                    format!(
                        "session {id} uses a different model than --model {}",
                        options.model
                    ),
                ));
            }
            (id.clone(), info["tip"].as_u64().unwrap_or(0))
        }
        None => {
            let header = call(
                "session.create",
                json!({
                    "cwd": workdir.display().to_string(),
                    "gateway": selection.gateway,
                    "model": selection.model,
                    "thinking": options.thinking.clone().unwrap_or_else(|| "off".into()),
                }),
            )?;
            let id = header["id"]
                .as_str()
                .ok_or_else(|| (Exit::Session, "the service returned no session id".into()))?
                .to_string();
            (id, 0)
        }
    };
    // Subscribe before submitting so no event is missed.
    call(
        "session.subscribe",
        json!({"session": session, "after": tip}),
    )?;
    let submitted = call("turn.submit", wire::turn_params(&session, &request))?;
    let doc = if submitted["status"] == "running" {
        let run_id = submitted["run_id"].as_str().unwrap_or_default().to_string();
        if progress {
            eprintln!("run {run_id} session {session} started");
        }
        // The service closes a turn at its timeout plus its graces; a turn
        // still open past that is one the service will never close.
        let deadline = Instant::now() + timeout + GRACE + CANCEL_GRACE;
        follow(&mut client, &session, &run_id, attended, progress, deadline)?
    } else {
        if progress {
            eprintln!(
                "run {} session {session} answered from the record",
                submitted["run_id"].as_str().unwrap_or_default()
            );
        }
        submitted
    };

    Ok(doc)
}

/// Follow the running turn to its `turn` event: progress on stderr, asks
/// answered at the terminal when a person is attending, a signal becomes a
/// cancel.
fn follow(
    client: &mut Client,
    session: &str,
    run_id: &str,
    attended: bool,
    progress: bool,
    deadline: Instant,
) -> Outcome<Value> {
    watch_signals(progress);
    let mut cancelled = false;
    let mut last_seq = 0u64;
    loop {
        if !cancelled {
            if let Some(signal) = ahi_unix::received() {
                eprintln!("{}: cancelling run {run_id}", signal.name());
                cancelled = true;
                let _ = client.call("turn.cancel", json!({"session": session, "run_id": run_id}));
            }
        }
        let event = match client.next_event(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    return Err((
                        Exit::Cancelled,
                        format!("run {run_id} did not close in time; the service never reported its turn"),
                    ));
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                let said = client.via_stderr();
                return Err((
                    Exit::Turn,
                    if said.is_empty() {
                        "the connection to the service closed before the turn ended".into()
                    } else {
                        format!("the connection to the service closed before the turn ended; the connect command said: {said}")
                    },
                ));
            }
        };
        match event {
            Event::Turn {
                run_id: ended,
                result,
                ..
            } if ended == run_id => return Ok(result),
            // Fell behind the stream: pick it up again from the last entry
            // seen; a `turn` event after that still ends the wait.
            Event::Lagged {
                session: ref lagged,
            } if *lagged == session => {
                if progress {
                    eprintln!(
                        "run {run_id}: fell behind the event stream; resubscribing from {last_seq}"
                    );
                }
                client
                    .call(
                        "session.subscribe",
                        json!({"session": session, "after": last_seq}),
                    )
                    .map_err(refusal)?;
            }
            Event::Entry { ref entry, .. }
                if entry["seq"].as_u64().is_some_and(|seq| {
                    last_seq = last_seq.max(seq);
                    false
                }) => {}
            Event::Entry { entry, .. } if progress => {
                if entry["type"] == "message" && entry["role"] == "tool" {
                    let name = entry["result"]["name"].as_str().unwrap_or("tool");
                    let first = entry["text"].as_str().unwrap_or_default();
                    report_tool(run_id, name, first, &entry["exit_code"]);
                }
            }
            Event::Ask {
                ask_id,
                calls,
                run_id: asked,
                ..
            } if asked == run_id => {
                let allow: Vec<bool> = if attended {
                    calls
                        .iter()
                        .map(|call| {
                            ask_terminal(
                                call["tool"].as_str().unwrap_or("tool"),
                                call["target"].as_str().unwrap_or("."),
                                call["detail"].as_str().unwrap_or_default(),
                            )
                        })
                        .collect()
                } else {
                    vec![false; calls.len()]
                };
                client
                    .call(
                        "ask.answer",
                        json!({"session": session, "ask_id": ask_id, "allow": allow}),
                    )
                    .map_err(refusal)?;
            }
            _ => {}
        }
    }
}
