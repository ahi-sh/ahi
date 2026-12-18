//! `ahi session`: reading the store, and moving sessions in and out of it.
//! Everything renders to a string the caller prints once.
//!
//! These commands read the state directory's session files by id, or a file
//! by path, and never anything a model can reach. Across machines a
//! coordinator runs them over ssh; `import` brings a ferried file into the
//! local store so one listing covers it.

use std::path::Path;

use serde_json::{json, Value};

use super::{
    open_store, Entry, Kind, ReadSession, Role, StoreError, StoredMessage, StoredToolCall,
    StoredToolPayload,
};
use crate::directories::Directories;
use crate::error::{Error, Result};

/// `ahi session list [--json]`: one row per session, newest first. Files
/// this ahi cannot read are named on stderr by the caller.
pub fn list(state: &Directories, json: bool) -> Result<(String, Vec<String>)> {
    let store = open_store(state);
    let (rows, skipped) = store.list().map_err(store_error)?;
    let mut out = String::new();
    if json {
        for row in &rows {
            let mut object = row.header.to_json();
            object["entries"] = json!(row.entries);
            object["turns"] = json!(row.turns);
            object["bytes"] = json!(row.bytes);
            if let Some((run_id, status)) = &row.last_turn {
                object["last_status"] = json!(status.as_str());
                object["last_run_id"] = json!(run_id);
            }
            out.push_str(&object.to_string());
            out.push('\n');
        }
        return Ok((out, skipped));
    }
    if rows.is_empty() {
        return Ok(("no sessions yet\n".to_string(), skipped));
    }
    for row in &rows {
        let last = row
            .last_turn
            .as_ref()
            .map(|(run_id, status)| format!("{} ({run_id})", status.as_str()))
            .unwrap_or_else(|| "no turn".to_string());
        let lineage = match &row.header.lineage {
            Some(lineage) => {
                let short_parent = &lineage.parent_session[..8.min(lineage.parent_session.len())];
                match &lineage.label {
                    Some(label) => format!("  [child of {short_parent} ({label})]"),
                    None => format!("  [child of {short_parent}]"),
                }
            }
            None => String::new(),
        };
        out.push_str(&format!(
            "{}  {}  {}/{}  {}  {} turn{}  last {}{}\n",
            row.header.id,
            row.header.started,
            row.header.gateway,
            row.header.model,
            row.header.cwd,
            row.turns,
            if row.turns == 1 { "" } else { "s" },
            last,
            lineage
        ));
    }
    Ok((out, skipped))
}

/// `ahi session show <id|path> [--json] [--branch <seq>]`: the active path
/// in conversation order, or the branch ending at `seq`; `--json` prints
/// the header and those entries as lines.
pub fn show(state: &Directories, target: &str, json: bool, branch: Option<u64>) -> Result<String> {
    let session = open(state, target)?;
    let from = match branch {
        Some(seq) => {
            if seq == 0 || seq > session.entries().len() as u64 {
                return Err(Error::new(format!(
                    "no entry {seq} in session {} ({} entries)",
                    session.id(),
                    session.entries().len()
                )));
            }
            Some(seq)
        }
        None => session.active_parent(),
    };
    let path = if branch.is_none() && !json {
        session.display_entries()
    } else {
        session.path_to_root(from)
    };
    let mut out = String::new();
    if json {
        out.push_str(&session.header().to_json().to_string());
        out.push('\n');
        for entry in path {
            out.push_str(&entry.to_json().to_string());
            out.push('\n');
        }
        return Ok(out);
    }
    let header = session.header();
    let lineage = match &header.lineage {
        Some(lineage) => match (&lineage.parent_run, &lineage.label) {
            (Some(run), Some(label)) => {
                format!("  parent {} (run {run}, {label})", lineage.parent_session)
            }
            (Some(run), None) => format!("  parent {} (run {run})", lineage.parent_session),
            (None, Some(label)) => format!("  parent {} ({label})", lineage.parent_session),
            (None, None) => format!("  parent {}", lineage.parent_session),
        },
        None => String::new(),
    };
    out.push_str(&format!(
        "session {}  {}/{}  {}  started {}  host {}{}\n",
        header.id, header.gateway, header.model, header.cwd, header.started, header.host, lineage
    ));
    let mut pending = String::new();
    for entry in path {
        match &entry.kind {
            Kind::TextCheckpoint { delta } => pending.push_str(delta),
            Kind::Message(_) => pending.clear(),
            _ => {}
        }
        out.push_str(&render(entry));
    }
    if !pending.is_empty() {
        out.push_str(&format!("\n[unfinished reply]\n{pending}\n"));
    } else if branch.is_none() {
        if let Some(partial) = session.partial_notice() {
            out.push_str(&format!("\n{partial}\n"));
        }
    }
    Ok(out)
}

fn cache_summary(cache: &Value) -> String {
    let (Some(attempts), Some(measured)) = (
        cache["attempts"].as_u64(),
        cache["measured_attempts"].as_u64(),
    ) else {
        return String::new();
    };
    let rate = match (
        cache["cached_input_tokens"].as_u64(),
        cache["input_tokens"].as_u64(),
        cache["fraction"].as_f64(),
    ) {
        (Some(cached), Some(input), Some(fraction)) => {
            format!("{cached}/{input} tokens ({:.1}%)", fraction * 100.0)
        }
        _ => "unavailable".to_owned(),
    };
    format!("  input cache {rate}, {measured}/{attempts} attempts measured")
}

fn render(entry: &Entry) -> String {
    match &entry.kind {
        Kind::Message(StoredMessage {
            role: Role::Operator,
            text,
            ..
        }) => format!("\n> {}\n", text.trim_end()),
        Kind::Message(StoredMessage {
            role: Role::Assistant,
            text,
            tool,
            ..
        }) => {
            let mut out = String::new();
            if !text.trim().is_empty() {
                out.push_str(&format!("\n{}\n", text.trim_end()));
            }
            if let Some(StoredToolPayload::Calls { calls, .. }) = tool {
                for call in calls {
                    out.push_str(&format!("  [call {} {}]\n", call.name, target_of(call)));
                }
            }
            out
        }
        Kind::Message(StoredMessage {
            role: Role::Tool { exit_code },
            text,
            ..
        }) => format!(
            "  [tool exit {exit_code}] {}\n",
            text.lines().next().unwrap_or_default()
        ),
        Kind::Turn(turn) => format!(
            "— turn {} {}  {}{}\n",
            turn.run_id,
            turn.status.as_str(),
            entry.timestamp,
            cache_summary(&turn.result["input_cache"])
        ),
        Kind::ModelChange { gateway, model } => format!(
            "— {} switched model to {gateway}/{model}\n",
            entry.timestamp
        ),
        Kind::ThinkingChange { level } => format!("— thinking {level}\n"),
        Kind::SkillLoad {
            name,
            root,
            file,
            bytes,
            ..
        } => format!(
            "— skill {name}{} ({root}, {})\n",
            match file {
                Some(file) => format!(" {file}"),
                None => String::new(),
            },
            size(*bytes)
        ),
        Kind::TextCheckpoint { .. } => String::new(),
        Kind::ProviderAttempt { .. } => String::new(),
        Kind::CommandStarted { call_id } => format!("  [command started {call_id}]\n"),
        Kind::ChildTask(task) => format!("— {}\n", super::format_child_task(task)),
        Kind::Unknown(value) => format!(
            "— {} (an entry this ahi does not know)\n",
            value["type"].as_str().unwrap_or("?")
        ),
    }
}

fn size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

/// The path or argv a call names, for `show`: never the whole argument
/// object, which may hold file contents.
fn target_of(call: &StoredToolCall) -> String {
    if let Some(argv) = call.arguments.get("argv").and_then(Value::as_array) {
        return argv
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
    }
    call.arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or(".")
        .to_string()
}

/// `ahi session export <id> --to <path>`: a copy of the session file.
/// Refuses an existing destination.
pub fn export(state: &Directories, id: &str, to: &Path) -> Result<String> {
    let session = open_store(state).export(id, to).map_err(store_error)?;
    Ok(format!(
        "exported session {} ({} entries) to {}\n",
        session.id(),
        session.entries().len(),
        to.display()
    ))
}

/// `ahi session import <path>`: a session file into the store. A session
/// already present is extended by the file's new tail, or refused when the
/// histories differ.
pub fn import(state: &Directories, path: &Path) -> Result<String> {
    let (session, added) = open_store(state).import(path).map_err(store_error)?;
    Ok(format!(
        "imported session {} from {}: {added} new entr{}\n",
        session.id(),
        path.display(),
        if added == 1 { "y" } else { "ies" }
    ))
}

/// A session by id in the store, else a session file by path.
fn open(state: &Directories, target: &str) -> Result<ReadSession> {
    let store = open_store(state);
    if super::valid_id(target) {
        return store.open(target).map_err(store_error);
    }
    let path = Path::new(target);
    if path.is_file() {
        return ReadSession::read(path).map_err(store_error);
    }
    Err(Error::new(format!(
        "no session {target}: not a session id in {} and not a file",
        store.dir().display()
    )))
}

fn store_error(err: StoreError) -> Error {
    Error::new(err.to_string())
}
