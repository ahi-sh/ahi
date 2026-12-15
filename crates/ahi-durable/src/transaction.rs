use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    valid_run_id, Entry, Header, Kind, Role, Status, StoreError, StoredMessage, StoredToolPayload,
    Summary, SCHEMA,
};

const MAX_TRANSACTION_BYTES: usize = 128 * 1024 * 1024;

/// Immutable inputs to a run. The prompt itself is the operator entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub run_id: String,
    pub prompt_sha256: String,
    pub settings: Value,
}

/// A proposed tool call with no committed result. A proposal alone cannot establish dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedCall {
    pub proposal: u64,
    pub ordinal: usize,
    pub id: String,
    pub name: String,
    pub command_started: bool,
}

#[derive(Default)]
pub(super) struct History {
    pub submissions: HashMap<String, Submission>,
    pub pending: Option<String>,
    pub completed: HashMap<String, u64>,
    pub active: Option<u64>,
    pub unresolved: Vec<UnresolvedCall>,
    pub unidentified: bool,
    attempts: u64,
    first_call: usize,
    cursor: Option<u64>,
}

impl History {
    pub fn validate(
        &self,
        session: &str,
        prefix: &[Entry],
        entries: &[Entry],
        submission: Option<&Submission>,
    ) -> Result<(), StoreError> {
        let mut pending = self
            .pending
            .as_ref()
            .and_then(|id| self.submissions.get(id));
        let mut cursor = self.cursor;
        let mut attempts = self.attempts;
        if let Some(request) = submission {
            let [Entry {
                kind:
                    Kind::Message(StoredMessage {
                        role: Role::Operator,
                        text,
                        tool: None,
                        ..
                    }),
                ..
            }] = entries
            else {
                return Err(StoreError::Conflict(
                    "a submission requires one operator prompt".into(),
                ));
            };
            let mut anchor = entries[0].parent;
            while anchor != self.active {
                let entry = anchor
                    .and_then(|seq| seq.checked_sub(1))
                    .and_then(|index| prefix.get(index as usize));
                match entry {
                    Some(Entry {
                        kind: Kind::ModelChange { .. } | Kind::ThinkingChange { .. },
                        parent,
                        ..
                    }) => anchor = *parent,
                    _ => {
                        return Err(StoreError::Conflict(
                            "submission does not follow the active branch".into(),
                        ))
                    }
                }
            }
            if self.unidentified {
                return Err(StoreError::Conflict(
                    "unfinished legacy turn, inspect its effects and start a new session".into(),
                ));
            }
            if pending.is_some()
                || self.completed.contains_key(&request.run_id)
                || !valid_run_id(&request.run_id)
                || !request.settings.is_object()
                || request.prompt_sha256 != hex(&Sha256::digest(text.as_bytes()))
            {
                return Err(StoreError::Conflict(
                    "invalid or competing session submission".into(),
                ));
            }
            return Ok(());
        }
        let mut closed = std::collections::HashSet::new();
        for entry in entries {
            if let Kind::ProviderAttempt { run_id, attempt } = &entry.kind {
                attempts += 1;
                if pending.is_none_or(|request| request.run_id != *run_id) || *attempt != attempts {
                    return Err(StoreError::Conflict(
                        "provider attempt does not match the active run".into(),
                    ));
                }
            }
            if matches!(entry.kind, Kind::ChildTask(_)) {
                continue;
            }
            if let Some(request) = pending {
                if entry.parent != cursor
                    || matches!(
                        entry.kind,
                        Kind::Message(StoredMessage {
                            role: Role::Operator,
                            ..
                        })
                    )
                {
                    return Err(StoreError::Conflict(format!(
                        "run {} is unfinished",
                        request.run_id
                    )));
                }
                cursor = Some(entry.seq);
            }
            if let Kind::Turn(turn) = &entry.kind {
                if self.completed.contains_key(&turn.run_id) || !closed.insert(&turn.run_id) {
                    return Err(StoreError::Conflict(format!(
                        "run {} already settled",
                        turn.run_id
                    )));
                }
                if let Some(request) = pending.take() {
                    if request.run_id != turn.run_id
                        || request.prompt_sha256 != turn.prompt_sha256
                        || !turn.result.is_object()
                        || turn.result.get("session").is_some_and(|id| id != session)
                        || turn
                            .result
                            .get("run_id")
                            .is_some_and(|id| id != &turn.run_id)
                        || turn
                            .result
                            .get("status")
                            .is_some_and(|status| status != turn.status.as_str())
                        || turn
                            .result
                            .get("prompt_sha256")
                            .is_some_and(|digest| digest != &request.prompt_sha256)
                    {
                        return Err(StoreError::Conflict(
                            "turn does not settle the admitted request".into(),
                        ));
                    }
                } else if !self.submissions.is_empty() {
                    return Err(StoreError::Conflict(
                        "no active submission to settle".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn apply(&mut self, entries: &[Entry], submission: Option<Submission>) {
        if let Some(request) = submission {
            self.attempts = 0;
            self.pending = Some(request.run_id.clone());
            self.submissions.insert(request.run_id.clone(), request);
        }
        for entry in entries {
            match &entry.kind {
                Kind::ProviderAttempt { attempt, .. } => self.attempts = *attempt,
                Kind::Message(message) if message.role == Role::Operator => {
                    self.first_call = self.unresolved.len();
                    self.unidentified = self.pending.is_none();
                }
                Kind::Message(message) => match &message.tool {
                    Some(StoredToolPayload::Calls { calls, .. }) => {
                        self.unresolved
                            .extend(calls.iter().enumerate().map(|(ordinal, call)| {
                                UnresolvedCall {
                                    proposal: entry.seq,
                                    ordinal,
                                    id: call.id.clone(),
                                    name: call.name.clone(),
                                    command_started: false,
                                }
                            }));
                    }
                    Some(StoredToolPayload::Result { call_id, name, .. }) => {
                        if let Some(position) = self.unresolved[self.first_call..]
                            .iter()
                            .position(|call| call.id == *call_id && call.name == *name)
                        {
                            self.unresolved.remove(self.first_call + position);
                        }
                    }
                    None => {}
                },
                Kind::CommandStarted { call_id } => {
                    if let Some(call) = self.unresolved[self.first_call..]
                        .iter_mut()
                        .find(|call| call.id == *call_id)
                    {
                        call.command_started = true;
                    }
                }
                _ => {}
            }
            if !matches!(entry.kind, Kind::ChildTask(_)) {
                self.cursor = Some(entry.seq);
            }
            if let Kind::Turn(turn) = &entry.kind {
                self.completed.insert(turn.run_id.clone(), entry.seq);
                self.pending = None;
                self.unidentified = false;
                if turn.status == Status::Ok {
                    self.active = Some(entry.seq);
                }
            }
        }
    }
}

pub(super) type Checksum = [u8; 32];

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to a string cannot fail");
    }
    output
}

fn digest(previous: &Checksum, bytes: &[u8]) -> Checksum {
    Sha256::new()
        .chain_update(previous)
        .chain_update(bytes)
        .finalize()
        .into()
}

fn encode_line(
    output: &mut Vec<u8>,
    value: Value,
    previous: &mut Checksum,
) -> Result<(), StoreError> {
    let start = output.len();
    serde_json::to_writer(&mut *output, &value).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    if output.pop() != Some(b'}') {
        return Err(StoreError::Corrupt("expected a JSON object".into()));
    }
    *previous = digest(previous, &output[start..]);
    use std::io::Write;
    writeln!(output, ",\"_sha256\":\"{}\"}}", hex(previous))
        .map_err(|err| StoreError::Io(err.to_string()))?;
    if output.len() > MAX_TRANSACTION_BYTES {
        return Err(StoreError::Conflict(
            "session transaction exceeds 128 MiB".into(),
        ));
    }
    Ok(())
}

pub(super) fn header_bytes(header: &Header) -> Result<Vec<u8>, StoreError> {
    let mut bytes = Vec::new();
    encode_line(&mut bytes, header.to_json(), &mut [0; 32])?;
    Ok(bytes)
}

pub(super) fn encode(
    entries: &[Entry],
    request: Option<&Submission>,
    mut checksum: Checksum,
) -> Result<(Vec<u8>, Checksum), StoreError> {
    let mut bytes = Vec::new();
    let Some(first) = entries.first() else {
        return Ok((bytes, checksum));
    };
    let previous = first.seq - 1;
    let revision = previous + entries.len() as u64;
    for (index, entry) in entries.iter().enumerate() {
        let mut object = entry.to_json();
        if entry.seq != previous + index as u64 + 1
            || entry.parent.is_some_and(|p| p == 0 || p >= entry.seq)
        {
            return Err(StoreError::Conflict(
                "invalid entry sequence or parent".into(),
            ));
        }
        if let Kind::Unknown(_) = &entry.kind {
            if Entry::from_json(&object)? != *entry {
                return Err(StoreError::Conflict("invalid unknown entry".into()));
            }
        }
        for key in ["_previous", "_revision", "_submission", "_sha256"] {
            if object.get(key).is_some() {
                return Err(StoreError::Conflict(format!("reserved entry field {key}")));
            }
        }
        object["_previous"] = previous.into();
        object["_revision"] = revision.into();
        if let Some(request) = request {
            object["_submission"] = serde_json::json!(request);
        }
        encode_line(&mut bytes, object, &mut checksum)?;
    }
    Ok((bytes, checksum))
}

#[derive(Deserialize)]
struct Fields {
    seq: u64,
    parent: Option<u64>,
    #[serde(rename = "type")]
    kind: String,
    run_id: Option<Value>,
    status: Option<Value>,
    #[serde(rename = "_previous")]
    previous: Option<u64>,
    #[serde(rename = "_revision")]
    revision: Option<u64>,
}

pub(super) struct Snapshot {
    pub summary: Summary,
    pub checksum: Checksum,
    pub entries: Vec<Entry>,
    pub history: History,
}

fn verify(line: &[u8], previous: &mut Checksum) -> Result<(), StoreError> {
    const CHECKSUM_BYTES: usize = b",\"_sha256\":\"\"}\n".len() + 64;
    let expected = line
        .len()
        .checked_sub(CHECKSUM_BYTES)
        .and_then(|start| line.get(..start))
        .ok_or_else(|| StoreError::Corrupt("missing session checksum".into()))?;
    *previous = digest(previous, expected);
    let suffix = format!(",\"_sha256\":\"{}\"}}\n", hex(previous));
    if !line.ends_with(suffix.as_bytes()) {
        return Err(StoreError::Corrupt("session checksum mismatch".into()));
    }
    Ok(())
}

pub(super) fn scan(
    path: &Path,
    input: impl Read,
    summary_only: bool,
) -> Result<Snapshot, StoreError> {
    let corrupt = |problem: &str| StoreError::Corrupt(format!("{}: {problem}", path.display()));
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    let mut header: Option<Header> = None;
    let mut entries = Vec::new();
    let mut history = History::default();
    let mut checksum = [0; 32];
    let mut committed = checksum;
    let mut complete = 0;
    let mut count = 0;
    let mut revision = None;
    let mut bytes = 0;
    let mut turns = 0;
    let mut last_turn = None;
    let mut group_turns = 0;
    let mut group_last = None;
    let mut seq = 0;
    let mut submission = None;
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_TRANSACTION_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|err| StoreError::Io(format!("cannot read {}: {err}", path.display())))?;
        bytes += read as u64;
        if bytes - complete > MAX_TRANSACTION_BYTES as u64 {
            return Err(corrupt("transaction exceeds 128 MiB"));
        }
        if !line.ends_with(b"\n") {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) && header.as_ref().is_none_or(|h| h.schema == 1)
        {
            complete = bytes;
            continue;
        }
        let Some(current) = &header else {
            let value: Value =
                serde_json::from_slice(&line).map_err(|e| corrupt(&e.to_string()))?;
            let parsed = Header::from_json(&value)?;
            if parsed.schema == SCHEMA {
                verify(&line, &mut checksum)?;
                committed = checksum;
            } else if value.get("_sha256").is_some() {
                return Err(corrupt("invalid legacy header"));
            }
            header = Some(parsed);
            complete = bytes;
            continue;
        };
        let fields: Fields = serde_json::from_slice(&line).map_err(|e| corrupt(&e.to_string()))?;
        seq += 1;
        if fields.seq != seq || fields.parent.is_some_and(|p| p == 0 || p >= seq) {
            return Err(corrupt("invalid entry sequence or parent"));
        }
        if current.schema == SCHEMA {
            verify(&line, &mut checksum)?;
            if fields.previous != Some(count)
                || fields.revision.is_none_or(|end| end < seq)
                || revision.is_some_and(|end| Some(end) != fields.revision)
            {
                return Err(corrupt("invalid session revision"));
            }
            revision = fields.revision;
        } else if fields.previous.is_some() || fields.revision.is_some() {
            return Err(corrupt("mixed session formats"));
        }
        if fields.kind == "turn" {
            group_turns += 1;
            let status = fields
                .status
                .as_ref()
                .and_then(Value::as_str)
                .and_then(Status::parse)
                .ok_or_else(|| corrupt("invalid turn status"))?;
            group_last = Some((
                fields
                    .run_id
                    .as_ref()
                    .and_then(Value::as_str)
                    .ok_or_else(|| corrupt("missing run id"))?
                    .to_owned(),
                status,
            ));
        }
        if !summary_only {
            let mut value: Value =
                serde_json::from_slice(&line).map_err(|e| corrupt(&e.to_string()))?;
            if current.schema == SCHEMA {
                if let Some(object) = value.as_object_mut() {
                    for key in ["_sha256", "_previous", "_revision"] {
                        object.shift_remove(key);
                    }
                    if let Some(metadata) = object.shift_remove("_submission") {
                        submission = Some(
                            serde_json::from_value(metadata)
                                .map_err(|e| corrupt(&e.to_string()))?,
                        );
                    }
                }
            }
            entries.push(Entry::from_json(&value)?);
        }
        if revision.is_none_or(|end| end == seq) {
            if !summary_only {
                let (prefix, batch) = entries.split_at(count as usize);
                if current.schema == SCHEMA {
                    history
                        .validate(&current.id, prefix, batch, submission.as_ref())
                        .map_err(|err| corrupt(&err.to_string()))?;
                }
                history.apply(batch, submission.take());
            }
            complete = bytes;
            count = seq;
            committed = checksum;
            revision = None;
            turns += group_turns;
            group_turns = 0;
            if let Some(last) = group_last.take() {
                last_turn = Some(last);
            }
        }
    }
    entries.truncate(count as usize);
    Ok(Snapshot {
        summary: Summary {
            header: header.ok_or_else(|| corrupt("no complete header line"))?,
            entries: count as usize,
            turns,
            last_turn,
            bytes: complete,
        },
        checksum: committed,
        entries,
        history,
    })
}
