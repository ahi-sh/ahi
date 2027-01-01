//! The durable session store: a directory of JSONL session files, and typed
//! read-only ([`ReadSession`]) vs exclusively lock-held ([`HeldSession`]) handles.
//!
//! `<dir>/<id>.jsonl`, owner-only on Unix. A session is appended to only while
//! held under an exclusive writer lock. Readers expose complete transactions.
//! Schema 1 files migrate on first append, preserving the original in v1/.

use crate::{
    ownership::{self, Staged},
    transaction::{self, Checksum, History},
    Submission, SCHEMA,
};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::session::{
    valid_id, ChildTask, Entry, Header, Kind, Role, Settings, Status, StoreError, StoredMessage,
    Turn,
};

/// A session file at or past this size takes no new turn: the next
/// `turn.submit` is refused with `limit` and a new session is the answer.
/// A turn in flight finishes; the budget bounds growth, not a write.
pub const SESSION_BUDGET: u64 = 64 * 1024 * 1024;

pub struct Store {
    dir: PathBuf,
}

/// One row of `list`: the header and what the file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub header: Header,
    pub entries: usize,
    pub turns: usize,
    /// The last `turn` entry's run id and status, if any turn closed.
    pub last_turn: Option<(String, Status)>,
    /// Bytes of whole lines in the file.
    pub bytes: u64,
}

impl Summary {
    /// Verify framing and count complete transactions without materializing tool payloads.
    pub fn scan(path: &Path) -> Result<Self, StoreError> {
        let file = File::open(path).map_err(|err| io(path, "cannot read", err))?;
        Ok(transaction::scan(path, file, true)?.summary)
    }
}

impl Store {
    /// Construct a store rooted at `dir` (typically `<state>/sessions`).
    pub fn open_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Where the store lives, for messages.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    /// A new session file with `header` as its first line.
    pub fn create(&self, header: Header) -> Result<HeldSession, StoreError> {
        if header.schema != SCHEMA || Header::from_json(&header.to_json())? != header {
            return Err(StoreError::Schema(
                "invalid header for a new session".into(),
            ));
        }
        self.install(
            &self.path(&header.id),
            &transaction::header_bytes(&header)?,
            None,
        )
    }

    fn install(
        &self,
        path: &Path,
        bytes: &[u8],
        previous: Option<&HeldSession>,
    ) -> Result<HeldSession, StoreError> {
        create_private_dir(&self.dir)
            .map_err(|err| io(&self.dir, "cannot create session directory", err))?;
        let staged = Staged::new(path, bytes)?;
        let session = ReadSession::decode(path, bytes)?;
        if session.complete != bytes.len() as u64 || self.path(session.id()) != path {
            return Err(StoreError::Corrupt(
                "incomplete or misidentified session".into(),
            ));
        }
        if let Some(old) = previous {
            old.check_length()?;
        }
        let writer = staged.publish(path, previous.is_some())?;
        Ok(HeldSession {
            session,
            writer,
            poisoned: false,
            unsynced: false,
        })
    }

    /// The session with `id`, to read. It cannot be appended to.
    pub fn open(&self, id: &str) -> Result<ReadSession, StoreError> {
        let session = ReadSession::read(&self.existing(id)?)?;
        session.check_id(id)?;
        Ok(session)
    }

    /// The session with `id`, to write: held under an advisory lock until
    /// it is dropped. `Conflict` when another process holds it. A torn
    /// last line is cut off so the first append starts a whole line.
    pub fn hold(&self, id: &str) -> Result<HeldSession, StoreError> {
        HeldSession::hold(&self.existing(id)?, id)
    }

    fn existing(&self, id: &str) -> Result<PathBuf, StoreError> {
        if !valid_id(id) {
            return Err(StoreError::NotFound(format!(
                "`{id}` is not a session id (a lower-case UUID)"
            )));
        }
        let path = self.path(id);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(StoreError::Conflict(
                    "session must be a regular file".into(),
                ))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(format!(
                    "no session {id} in {}",
                    self.dir.display()
                )))
            }
            Err(err) => return Err(io(&path, "cannot inspect", err)),
        }
        Ok(path)
    }

    /// Every session, newest first. A file this ahi cannot read is skipped
    /// with its problem, never a failure for the whole listing.
    pub fn list(&self) -> Result<(Vec<Summary>, Vec<String>), StoreError> {
        let mut rows = Vec::new();
        let mut skipped = Vec::new();
        let dir = match fs::read_dir(&self.dir) {
            Ok(dir) => dir,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((rows, skipped)),
            Err(err) => return Err(io(&self.dir, "cannot read", err)),
        };
        for entry in dir {
            let path = entry
                .map_err(|err| io(&self.dir, "cannot read", err))?
                .path();
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                skipped.push(format!("{} is not a regular session file", path.display()));
                continue;
            }
            match Summary::scan(&path) {
                Ok(summary) if path == self.path(&summary.header.id) => rows.push(summary),
                Ok(_) => skipped.push(format!(
                    "{} has a mismatched session identifier",
                    path.display()
                )),
                Err(err) => skipped.push(format!("{}: {err}", path.display())),
            }
        }
        rows.sort_by(|a, b| b.header.started.cmp(&a.header.started));
        Ok((rows, skipped))
    }

    /// Copy the session `id` to `to`, which must not exist.
    pub fn export(&self, id: &str, to: &Path) -> Result<ReadSession, StoreError> {
        let path = self.existing(id)?;
        let mut source = File::open(&path).map_err(|err| io(&path, "cannot open", err))?;
        let session = ReadSession::decode(&path, &mut source)?;
        session.check_id(id)?;
        let bytes = prefix(&mut source, &path, session.complete)?;
        let directory = to
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let destination = directory.join(
            to.file_name()
                .ok_or_else(|| StoreError::Conflict("missing export filename".into()))?,
        );
        Staged::new(&destination, &bytes)?.publish(&destination, false)?;
        Ok(session)
    }

    /// Publish only validated committed history. Replace a prefix under both writer locks.
    pub fn import(&self, from: &Path) -> Result<(HeldSession, usize), StoreError> {
        let mut source = File::open(from).map_err(|err| io(from, "cannot read", err))?;
        let incoming = ReadSession::decode(from, &mut source)?;
        let path = self.path(incoming.id());
        let existing = match self.hold(incoming.id()) {
            Ok(session) => Some(session),
            Err(StoreError::NotFound(_)) => None,
            Err(err) => return Err(err),
        };
        let bytes = prefix(&mut source, from, incoming.complete)?;
        let mut added = incoming.entries.len();
        if let Some(mut stored) = existing {
            let mut header = stored.header.clone();
            header.schema = incoming.header.schema;
            if header != incoming.header
                || !incoming.entries.starts_with(&stored.entries)
                || !stored
                    .history
                    .submissions
                    .iter()
                    .all(|(id, request)| incoming.submission(id) == Some(request))
            {
                return Err(StoreError::Conflict(format!(
                    "session {} has a different history",
                    incoming.id()
                )));
            }
            added -= stored.entries.len();
            if stored.header.schema == SCHEMA && incoming.header.schema == SCHEMA {
                let length = stored.complete;
                if !bytes.starts_with(&prefix(&mut stored.writer, &path, length)?) {
                    return Err(StoreError::Conflict(
                        "transaction boundaries or history differ".into(),
                    ));
                }
            }
            if added == 0 {
                return Ok((stored, 0));
            }
            if stored.header.schema == SCHEMA && incoming.header.schema != SCHEMA {
                return Err(StoreError::Conflict(
                    "cannot extend a versioned session with legacy data".into(),
                ));
            }
            if stored.header.schema == 1 && incoming.header.schema == SCHEMA {
                stored.archive_legacy()?;
            }
            return Ok((self.install(&path, &bytes, Some(&stored))?, added));
        }
        Ok((self.install(&path, &bytes, None)?, added))
    }
}

fn prefix(file: &mut File, path: &Path, size: u64) -> Result<Vec<u8>, StoreError> {
    let mut bytes = Vec::new();
    file.rewind()
        .and_then(|()| file.take(size).read_to_end(&mut bytes))
        .map_err(|err| io(path, "cannot read", err))?;
    if bytes.len() as u64 != size {
        return Err(StoreError::Conflict("session changed during copy".into()));
    }
    Ok(bytes)
}

/// Read-only view of a session file. Exposes queries and restore, never `append`.
pub struct ReadSession {
    path: PathBuf,
    header: Header,
    entries: Vec<Entry>,
    /// Bytes of whole lines: where the next line goes.
    complete: u64,
    checksum: Checksum,
    history: History,
}

/// Exclusively lock-held session handle that may append entries in place.
/// Derefs to [`ReadSession`] for all read-only queries.
pub struct HeldSession {
    session: ReadSession,
    writer: File,
    poisoned: bool,
    unsynced: bool,
}

impl std::ops::Deref for HeldSession {
    type Target = ReadSession;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl HeldSession {
    /// Read `path` for writing: lock first, then read what the lock
    /// guarantees is settled, then cut a torn last line.
    fn hold(path: &Path, id: &str) -> Result<Self, StoreError> {
        let mut writer = ownership::acquire(path)?;
        let session = ReadSession::decode(path, &mut writer)?;
        session.check_id(id)?;
        let mut held = Self {
            session,
            writer,
            poisoned: false,
            unsynced: false,
        };
        let length = held
            .writer
            .metadata()
            .map_err(|err| io(path, "cannot inspect", err))?
            .len();
        if length != held.complete {
            if held.header.schema == 1 {
                held.archive_legacy()?;
            }
            held.writer
                .set_len(held.complete)
                .and_then(|()| held.writer.sync_data())
                .map_err(|err| io(path, "cannot repair incomplete transaction", err))?;
        }
        Ok(held)
    }

    fn archive_legacy(&mut self) -> Result<(), StoreError> {
        let path = self.path().to_owned();
        let directory = path
            .parent()
            .ok_or_else(|| StoreError::Io("missing session directory".into()))?
            .join("v1");
        create_private_dir(&directory)
            .map_err(|err| io(&directory, "cannot create archive", err))?;
        let destination = directory.join(format!("{}.jsonl", self.id()));
        let size = self
            .writer
            .metadata()
            .map_err(|err| io(&path, "cannot inspect", err))?
            .len();
        let bytes = prefix(&mut self.writer, &path, size)?;
        if destination
            .try_exists()
            .map_err(|err| io(&destination, "cannot check archive", err))?
        {
            let archived = fs::read(&destination)
                .map_err(|err| io(&destination, "cannot verify archive", err))?;
            if archived != bytes
                && !(bytes.len() as u64 == self.complete
                    && archived.starts_with(&bytes)
                    && !archived[bytes.len()..].contains(&b'\n'))
            {
                return Err(StoreError::Conflict(
                    "the schema 1 archive differs from this session".into(),
                ));
            }
        } else {
            Staged::new(&destination, &bytes)?.publish(&destination, false)?;
        }
        Ok(())
    }

    fn migrate(&mut self) -> Result<(), StoreError> {
        self.archive_legacy()?;
        let mut header = self.header.clone();
        header.schema = SCHEMA;
        let mut bytes = transaction::header_bytes(&header)?;
        let mut checksum = ReadSession::decode(self.path(), &bytes[..])?.checksum;
        for entry in &self.entries {
            let (encoded, next) = transaction::encode(std::slice::from_ref(entry), None, checksum)?;
            bytes.extend(encoded);
            checksum = next;
        }
        let dir = self
            .path()
            .parent()
            .ok_or_else(|| StoreError::Io("missing session directory".into()))?;
        *self = Store::open_dir(dir).install(self.path(), &bytes, Some(self))?;
        Ok(())
    }

    /// Commit an operator message and its immutable request identity together.
    pub fn submit_at(
        &mut self,
        parent: Option<u64>,
        timestamp: String,
        submission: Submission,
        prompt: String,
    ) -> Result<&[Entry], StoreError> {
        if self.over_budget() {
            return Err(StoreError::Conflict("session size limit reached".into()));
        }
        let operator = Kind::Message(StoredMessage {
            role: Role::Operator,
            text: prompt,
            tool: None,
            presentation: None,
        });
        self.commit(parent, timestamp, vec![operator], Some(submission), true)
    }

    /// Append one transaction. Text checkpoints may wait for the next synchronization.
    pub fn append_at(
        &mut self,
        parent: Option<u64>,
        timestamp: String,
        kinds: Vec<Kind>,
    ) -> Result<&[Entry], StoreError> {
        self.commit(parent, timestamp, kinds, None, true)
    }

    /// Append one transaction without calling `sync_data()` yet. Callers must
    /// invoke [`Self::sync_data`] before releasing dependent work.
    pub fn append_at_unsynced(
        &mut self,
        parent: Option<u64>,
        timestamp: String,
        kinds: Vec<Kind>,
    ) -> Result<&[Entry], StoreError> {
        self.commit(parent, timestamp, kinds, None, false)
    }

    fn commit(
        &mut self,
        parent: Option<u64>,
        timestamp: String,
        kinds: Vec<Kind>,
        submission: Option<Submission>,
        sync: bool,
    ) -> Result<&[Entry], StoreError> {
        let first = self.session.entries.len();
        if kinds.is_empty() {
            return Ok(&self.session.entries[first..]);
        }
        let mut previous = parent;
        let mut new = Vec::with_capacity(kinds.len());
        for (offset, kind) in kinds.into_iter().enumerate() {
            let seq = (first + offset) as u64 + 1;
            new.push(Entry {
                seq,
                parent: previous,
                timestamp: timestamp.clone(),
                kind,
            });
            previous = Some(seq);
        }
        self.session
            .history
            .validate(self.id(), self.entries(), &new, submission.as_ref())?;
        if self.header.schema == 1 {
            self.migrate()?;
        }
        let (bytes, checksum) = transaction::encode(&new, submission.as_ref(), self.checksum)?;
        self.check_length()?;
        self.poisoned = true;
        self.writer
            .seek(SeekFrom::End(0))
            .and_then(|_| self.writer.write_all(&bytes))
            .map_err(|err| io(self.path(), "cannot write", err))?;
        let should_sync = sync
            && !new
                .iter()
                .all(|e| matches!(e.kind, Kind::TextCheckpoint { .. }));
        if should_sync {
            self.writer
                .sync_data()
                .map_err(|err| io(self.path(), "cannot sync", err))?;
            self.unsynced = false;
        } else {
            self.unsynced = true;
        }
        self.session.complete += bytes.len() as u64;
        self.session.checksum = checksum;
        self.session.history.apply(&new, submission);
        self.session.entries.extend(new);
        self.poisoned = false;
        Ok(&self.session.entries[first..])
    }

    fn check_length(&self) -> Result<(), StoreError> {
        if self.poisoned {
            return Err(StoreError::Conflict(
                "previous write failed, reopen the session".into(),
            ));
        }
        let length = ownership::check_path(&self.writer, self.path())?;
        if length != self.session.complete {
            return Err(StoreError::Conflict(format!(
                "{} changed under its writer; nothing was written",
                self.session.path.display()
            )));
        }
        Ok(())
    }

    /// Confirm all preceding appends before the caller releases dependent work.
    pub fn sync_data(&mut self) -> Result<(), StoreError> {
        self.check_length()?;
        if !self.unsynced {
            return Ok(());
        }
        self.poisoned = true;
        self.writer
            .sync_data()
            .map_err(|err| io(self.path(), "cannot sync", err))?;
        self.poisoned = false;
        self.unsynced = false;
        Ok(())
    }
}

impl ReadSession {
    pub fn read(path: &Path) -> Result<Self, StoreError> {
        Self::decode(
            path,
            File::open(path).map_err(|err| io(path, "cannot read", err))?,
        )
    }

    fn decode(path: &Path, input: impl Read) -> Result<Self, StoreError> {
        let snapshot = transaction::scan(path, input, false)?;
        Ok(Self {
            path: path.to_owned(),
            header: snapshot.summary.header,
            entries: snapshot.entries,
            complete: snapshot.summary.bytes,
            checksum: snapshot.checksum,
            history: snapshot.history,
        })
    }

    fn check_id(&self, id: &str) -> Result<(), StoreError> {
        if self.id() != id {
            return Err(StoreError::Corrupt(
                "session identifier does not match its filename".into(),
            ));
        }
        Ok(())
    }

    pub fn submission(&self, run_id: &str) -> Option<&Submission> {
        self.history.submissions.get(run_id)
    }

    pub fn pending_submission(&self) -> Option<&Submission> {
        self.history
            .pending
            .as_deref()
            .and_then(|run| self.submission(run))
    }

    pub fn unresolved_calls(&self) -> &[crate::UnresolvedCall] {
        &self.history.unresolved
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn id(&self) -> &str {
        &self.header.id
    }

    /// Every entry, in write order.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Entries after `seq` in write order; `0` is everything.
    pub fn entries_after(&self, seq: u64) -> &[Entry] {
        let start = (seq as usize).min(self.entries.len());
        &self.entries[start..]
    }

    /// The last entry written.
    pub fn tip(&self) -> Option<u64> {
        self.entries.last().map(|entry| entry.seq)
    }

    /// The entry a new turn hangs off: the last `turn` that succeeded, or
    /// the root when none has. Other branches are left where they are.
    pub fn active_parent(&self) -> Option<u64> {
        self.history.active
    }

    /// Entries from `from` back to the root, in conversation order.
    pub fn path_to_root(&self, from: Option<u64>) -> Vec<&Entry> {
        let mut path = Vec::new();
        let mut next = from;
        while let Some(seq) = next.filter(|seq| *seq != 0) {
            let Some(entry) = self.entries.get(seq as usize - 1) else {
                break;
            };
            path.push(entry);
            next = entry.parent;
        }
        path.reverse();
        path
    }

    /// Display-only tail of the newest unfinished or cancelled turn. Never
    /// promote a partial turn to the successful branch used for inference.
    pub fn partial_notice(&self) -> Option<String> {
        let mut notices = Vec::new();
        if self.history.unidentified {
            notices.push("An unfinished legacy turn has no request identity. Inspect its effects before starting a new session.".into());
        }
        if let Some(request) = self.pending_submission() {
            notices.push(format!("Run {} has no recorded outcome. Inspect its effects before starting a new session.", request.run_id));
        }
        for call in self.unresolved_calls() {
            let evidence = if call.command_started {
                "command started"
            } else {
                "dispatch unconfirmed"
            };
            notices.push(format!(
                "Entry {} call {} ({}) has no result, {evidence}. Effects unknown.",
                call.proposal,
                call.ordinal + 1,
                call.name
            ));
        }
        if let Some(text) = self.partial_text() {
            notices.push(text);
        }
        (!notices.is_empty()).then(|| notices.join("\n"))
    }

    fn partial_text(&self) -> Option<String> {
        let last = self.entries.iter().rev().find(|entry| {
            !matches!(
                entry.kind,
                Kind::ChildTask(_) | Kind::ModelChange { .. } | Kind::ThinkingChange { .. }
            )
        })?;
        let label = match &last.kind {
            Kind::Turn(turn) if turn.status == Status::Ok => return None,
            Kind::Turn(turn) => turn.status.as_str(),
            _ => "unfinished (possibly interrupted)",
        };
        let mut chunks = Vec::new();
        let mut cursor = if matches!(last.kind, Kind::Turn(_)) {
            last.parent
        } else {
            Some(last.seq)
        };
        while let Some(seq) = cursor {
            let entry = &self.entries[seq as usize - 1];
            match &entry.kind {
                Kind::TextCheckpoint { delta } => chunks.push(delta.as_str()),
                Kind::Message(message) => {
                    if chunks.is_empty()
                        && message.role == Role::Assistant
                        && message.tool.is_none()
                    {
                        chunks.push(&message.text);
                    }
                    break;
                }
                Kind::Turn(_) => break,
                _ => {}
            }
            cursor = entry.parent;
        }
        if chunks.is_empty() {
            return None;
        }
        chunks.reverse();
        Some(format!(
            "Last turn {label} — partial reply (not sent on resume):\n{}",
            chunks.concat()
        ))
    }

    /// Model selections and child-task records are session-wide, including
    /// updates written after the last completed turn. Interleave them with the
    /// active conversation for display only; fold multiple `ChildTask` updates
    /// for the same `task_id` down to the latest state; never replay
    /// failed-branch messages or notices into inference.
    pub fn display_entries(&self) -> Vec<&Entry> {
        let path = self.path_to_root(self.active_parent());
        let mut active = path.iter().map(|entry| entry.seq).peekable();
        let mut latest_task_seq: std::collections::HashMap<&str, u64> =
            std::collections::HashMap::new();
        for entry in &self.entries {
            if let Kind::ChildTask(task) = &entry.kind {
                latest_task_seq.insert(task.task_id.as_str(), entry.seq);
            }
        }
        self.entries
            .iter()
            .filter(|entry| {
                if active.next_if_eq(&entry.seq).is_some() {
                    !matches!(entry.kind, Kind::ChildTask(_))
                        || matches!(&entry.kind, Kind::ChildTask(task) if latest_task_seq.get(task.task_id.as_str()) == Some(&entry.seq))
                } else {
                    match &entry.kind {
                        Kind::ModelChange { .. } => true,
                        Kind::ChildTask(task) => {
                            latest_task_seq.get(task.task_id.as_str()) == Some(&entry.seq)
                        }
                        _ => false,
                    }
                }
            })
            .collect()
    }

    /// Folded child-task records in first-seen order, each carrying its latest
    /// durable state.
    pub fn child_tasks(&self) -> Vec<&ChildTask> {
        let mut order: Vec<&str> = Vec::new();
        let mut latest: std::collections::HashMap<&str, &ChildTask> =
            std::collections::HashMap::new();
        for entry in &self.entries {
            if let Kind::ChildTask(task) = &entry.kind {
                if !latest.contains_key(task.task_id.as_str()) {
                    order.push(task.task_id.as_str());
                }
                latest.insert(task.task_id.as_str(), task);
            }
        }
        order
            .into_iter()
            .filter_map(|id| latest.get(id).copied())
            .collect()
    }

    /// The model and thinking level in force: the header's, then every
    /// change in the order it was made. A change is a setting, not a step
    /// of the conversation, so one announced before a turn that then failed
    /// still holds; the failed branch loses its messages, not the operator's
    /// choice.
    pub fn settings(&self) -> Settings {
        let mut settings = Settings {
            gateway: self.header.gateway.clone(),
            model: self.header.model.clone(),
            thinking: self.header.thinking.clone(),
        };
        for entry in &self.entries {
            match &entry.kind {
                Kind::ModelChange { gateway, model } => {
                    settings.gateway = gateway.clone();
                    settings.model = model.clone();
                }
                Kind::ThinkingChange { level } => settings.thinking = level.clone(),
                _ => {}
            }
        }
        settings
    }

    /// The `turn` entry written for `run_id`, if this session has one.
    pub fn find_turn(&self, run_id: &str) -> Option<&Entry> {
        let seq = *self.history.completed.get(run_id)?;
        self.entries.get(seq as usize - 1)
    }

    /// The last assistant text before the turn at `seq` on its branch: the
    /// answer that turn produced.
    pub fn answer_of(&self, seq: u64) -> Option<String> {
        let turn = self.entries.get(seq.checked_sub(1)? as usize)?;
        self.path_to_root(turn.parent)
            .into_iter()
            .rev()
            .take_while(|entry| !matches!(entry.kind, Kind::Turn(_)))
            .find_map(|entry| match &entry.kind {
                Kind::Message(StoredMessage {
                    role: Role::Assistant,
                    text,
                    ..
                }) => Some(text.clone()),
                _ => None,
            })
    }

    pub fn summary(&self) -> Summary {
        let turns: Vec<&Turn> = self
            .entries
            .iter()
            .filter_map(|entry| match &entry.kind {
                Kind::Turn(turn) => Some(turn),
                _ => None,
            })
            .collect();
        Summary {
            header: self.header.clone(),
            entries: self.entries.len(),
            turns: turns.len(),
            last_turn: turns.last().map(|turn| (turn.run_id.clone(), turn.status)),
            bytes: self.complete,
        }
    }

    /// Bytes of whole lines in the file.
    pub fn bytes(&self) -> u64 {
        self.complete
    }

    /// Whether the file has reached `SESSION_BUDGET`.
    pub fn over_budget(&self) -> bool {
        self.complete >= SESSION_BUDGET
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        if path.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session directory must not be a symlink",
            ));
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    match builder.create(path) {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Ok(()) => sync_dir(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        ),
        result => result,
    }
}

pub(super) fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

pub(super) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

pub(super) fn io(path: &Path, what: &str, err: std::io::Error) -> StoreError {
    StoreError::Io(format!("{what} {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SCHEMA;
    use serde_json::json;

    fn temp_store_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "ahi-durable-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn header(id: &str) -> Header {
        Header {
            id: id.into(),
            started: "2026-01-01T00:00:00Z".into(),
            host: "test-host".into(),
            cwd: "/workspace".into(),
            gateway: "local".into(),
            model: "test-model".into(),
            thinking: "off".into(),
            ahi_version: "0.37.0".into(),
            schema: SCHEMA,
            lineage: None,
        }
    }

    #[test]
    fn store_create_append_reopen_and_torn_line_truncation() {
        let dir = temp_store_dir("torn");
        let store = Store::open_dir(&dir);
        let id = "11111111-1111-4111-8111-111111111111";

        let mut held = store.create(header(id)).unwrap();
        let added = held
            .append_at(
                None,
                "2026-01-01T00:00:01Z".into(),
                vec![
                    Kind::Message(StoredMessage {
                        role: Role::Operator,
                        text: "hello".into(),
                        tool: None,
                        presentation: None,
                    }),
                    Kind::Message(StoredMessage {
                        role: Role::Assistant,
                        text: "hi".into(),
                        tool: None,
                        presentation: None,
                    }),
                    Kind::Turn(Turn {
                        run_id: "run-1".into(),
                        status: Status::Ok,
                        prompt_sha256: "abc".into(),
                        result: json!({"status": "ok"}),
                    }),
                ],
            )
            .unwrap();
        assert_eq!(added.len(), 3);
        let path = held.path().to_path_buf();
        drop(held);

        // Append a torn line without trailing newline; ReadSession skips it and HeldSession truncates it.
        let mut raw = fs::OpenOptions::new().append(true).open(&path).unwrap();
        raw.write_all(br#"{"type":"text_checkpoint","seq":4,"delta":"part"#)
            .unwrap();
        drop(raw);

        let read = store.open(id).unwrap();
        assert_eq!(read.entries().len(), 3);
        assert_eq!(read.active_parent(), Some(3));
        assert_eq!(read.answer_of(3).as_deref(), Some("hi"));

        let mut held2 = store.hold(id).unwrap();
        let more = held2
            .append_at(
                held2.active_parent(),
                "2026-01-01T00:00:02Z".into(),
                vec![Kind::ModelChange {
                    gateway: "gw2".into(),
                    model: "m2".into(),
                }],
            )
            .unwrap();
        assert_eq!(more[0].seq, 4);
        assert_eq!(held2.settings().model, "m2");
        drop(held2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn header_lineage_round_trips_and_rejects_invalid_ids() {
        let dir = temp_store_dir("lineage");
        let store = Store::open_dir(&dir);
        let parent_id = "11111111-1111-4111-8111-111111111111";
        let child_id = "22222222-2222-4222-8222-222222222222";

        // Plain header omits lineage keys completely.
        let plain = header(parent_id);
        let plain_json = plain.to_json();
        assert!(plain_json.get("parent_session").is_none());
        assert_eq!(Header::from_json(&plain_json).unwrap(), plain);

        // Child header preserves lineage through store create/open/Summary::scan.
        let mut child = header(child_id);
        child.lineage = Some(crate::ChildLineage {
            parent_session: parent_id.into(),
            parent_run: Some("run-parent-1".into()),
            label: Some("reviewer".into()),
        });
        let held = store.create(child.clone()).unwrap();
        let child_path = held.path().to_path_buf();
        drop(held);
        assert_eq!(store.open(child_id).unwrap().header(), &child);
        assert_eq!(Summary::scan(&child_path).unwrap().header, child);

        // Invalid parent_session or parent_run is rejected.
        let mut bad_parent = child.to_json();
        bad_parent["parent_session"] = json!("../escape");
        assert!(matches!(
            Header::from_json(&bad_parent),
            Err(StoreError::Corrupt(_))
        ));
        let mut bad_run = child.to_json();
        bad_run["parent_run"] = json!("bad run with spaces");
        assert!(matches!(
            Header::from_json(&bad_run),
            Err(StoreError::Corrupt(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_task_entries_fold_in_display_and_do_not_trigger_partial_notice() {
        let dir = temp_store_dir("child-task");
        let store = Store::open_dir(&dir);
        let parent_id = "33333333-3333-4333-8333-333333333333";
        let child_id = "44444444-4444-4444-8444-444444444444";

        let mut held = store.create(header(parent_id)).unwrap();
        held.append_at(
            None,
            "2026-01-01T00:00:01Z".into(),
            vec![
                Kind::Message(StoredMessage {
                    role: Role::Operator,
                    text: "delegate tests".into(),
                    tool: None,
                    presentation: None,
                }),
                Kind::Message(StoredMessage {
                    role: Role::Assistant,
                    text: "started worker".into(),
                    tool: None,
                    presentation: None,
                }),
                Kind::Turn(Turn {
                    run_id: "r1".into(),
                    status: Status::Ok,
                    prompt_sha256: "abc".into(),
                    result: json!({"status": "ok"}),
                }),
            ],
        )
        .unwrap();
        // Append two transitions for the same task_id after Turn 1 closed.
        let task_running = crate::ChildTask {
            task_id: "task-1".into(),
            label: "tests".into(),
            summary: "run workspace tests".into(),
            child_session: child_id.into(),
            child_run: Some("cr1".into()),
            connector: None,
            status: crate::ChildTaskStatus::Running,
            effects: None,
            detail: None,
        };
        let mut task_done = task_running.clone();
        task_done.status = crate::ChildTaskStatus::Ok;
        task_done.effects = Some("none".into());
        task_done.detail = Some("all green".into());

        let anchor = held.active_parent();
        held.append_at(
            anchor,
            "2026-01-01T00:00:02Z".into(),
            vec![Kind::ChildTask(task_running)],
        )
        .unwrap();
        held.append_at(
            anchor,
            "2026-01-01T00:00:03Z".into(),
            vec![Kind::ChildTask(task_done.clone())],
        )
        .unwrap();
        drop(held);

        let read = store.open(parent_id).unwrap();
        assert!(read.partial_notice().is_none());
        assert_eq!(read.child_tasks(), vec![&task_done]);
        let displayed_tasks: Vec<&crate::ChildTask> = read
            .display_entries()
            .into_iter()
            .filter_map(|e| match &e.kind {
                Kind::ChildTask(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(displayed_tasks, vec![&task_done]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_at_unsynced_marks_session_unsynced_until_sync_data() {
        let dir = temp_store_dir("unsynced");
        let store = Store::open_dir(&dir);
        let id = "00000000-0000-4000-8000-0000000000bb";
        let mut held = store.create(header(id)).unwrap();
        assert!(!held.unsynced);
        let first = held
            .append_at_unsynced(
                None,
                "2026-01-01T00:00:01Z".into(),
                vec![Kind::Message(StoredMessage {
                    role: Role::Operator,
                    text: "hi".into(),
                    tool: None,
                    presentation: None,
                })],
            )
            .unwrap()[0]
            .seq;
        assert!(held.unsynced);
        held.sync_data().unwrap();
        assert!(!held.unsynced);
        held.append_at_unsynced(
            Some(first),
            "2026-01-01T00:00:02Z".into(),
            vec![Kind::Message(StoredMessage {
                role: Role::Assistant,
                text: "hello".into(),
                tool: None,
                presentation: None,
            })],
        )
        .unwrap();
        assert!(held.unsynced);
        held.sync_data().unwrap();
        assert!(!held.unsynced);
        drop(held);

        let read = store.open(id).unwrap();
        assert_eq!(read.entries().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
