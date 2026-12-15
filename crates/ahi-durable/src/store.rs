//! The durable session store: a directory of JSONL session files, and typed
//! read-only ([`ReadSession`]) vs exclusively lock-held ([`HeldSession`]) handles.
//!
//! `<dir>/<id>.jsonl`, owner-only on Unix. A session is appended to only while
//! held under an advisory lock (`hold` / `create`), truncating any torn last
//! line before the first append and syncing data at durability commit
//! boundaries (`create`, `Kind::Turn`, and `import`).

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::session::{
    valid_id, ChildTask, Entry, Header, Kind, Role, Settings, Status, StoreError, StoredMessage,
    Turn,
};

/// How long `hold` keeps trying a lock another description still has.
const LOCK_PATIENCE: std::time::Duration = std::time::Duration::from_millis(250);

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
    /// The summary of a session file, read line by line: the header is
    /// parsed, each entry line is parsed only for its type and, for a turn,
    /// its run id and status, and nothing is kept. A torn last line is
    /// skipped as [`ReadSession::read`] skips it; a bad line is the file's problem.
    /// Deserializes only the small summary fields (`type`, `run_id`, `status`)
    /// after the header line so multi-MiB tool/replay payloads are skipped
    /// directly by serde without building a `serde_json::Value` DOM.
    pub fn scan(path: &Path) -> Result<Self, StoreError> {
        #[derive(serde::Deserialize)]
        struct ScanLine<'a> {
            #[serde(rename = "type", borrow)]
            kind: Option<&'a str>,
            #[serde(borrow)]
            run_id: Option<&'a str>,
            #[serde(borrow)]
            status: Option<&'a str>,
        }

        let file = File::open(path).map_err(|err| io(path, "cannot read", err))?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut header = None;
        let mut entries = 0usize;
        let mut turns = 0usize;
        let mut last_turn = None;
        let mut bytes = 0u64;
        loop {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .map_err(|err| io(path, "cannot read", err))?;
            if read == 0 || !line.ends_with('\n') {
                break;
            }
            bytes += read as u64;
            if line.trim().is_empty() {
                continue;
            }
            if header.is_none() {
                let value = parse_line(path, &line)?;
                header = Some(Header::from_json(&value)?);
                continue;
            }
            let parsed: ScanLine<'_> = serde_json::from_str(&line).map_err(|err| {
                StoreError::Corrupt(format!("{}: invalid json ({err})", path.display()))
            })?;
            entries += 1;
            if parsed.kind == Some("turn") {
                turns += 1;
                let run_id = parsed.run_id.unwrap_or_default().to_string();
                let status = parsed.status.and_then(Status::parse).ok_or_else(|| {
                    StoreError::Corrupt(format!("{}: a turn without a status", path.display()))
                })?;
                last_turn = Some((run_id, status));
            }
        }
        let header = header.ok_or_else(|| {
            StoreError::Corrupt(format!("{}: no complete header line", path.display()))
        })?;
        Ok(Self {
            header,
            entries,
            turns,
            last_turn,
            bytes,
        })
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
        create_private_dir(&self.dir)
            .map_err(|err| io(&self.dir, "cannot create the session directory", err))?;
        let path = self.path(&header.id);
        let mut file = private_file()
            .read(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| io(&path, "cannot create", err))?;
        if !ahi_unix::try_lock_exclusive(&file).map_err(|err| io(&path, "cannot lock", err))? {
            return Err(StoreError::Conflict(format!(
                "session {} is held by another process",
                header.id
            )));
        }
        let line = format!("{}\n", header.to_json());
        file.write_all(line.as_bytes())
            .and_then(|()| file.sync_data())
            .map_err(|err| io(&path, "cannot write", err))?;
        sync_dir(&self.dir).map_err(|err| io(&self.dir, "cannot sync session directory", err))?;
        Ok(HeldSession {
            session: ReadSession {
                path,
                header,
                entries: Vec::new(),
                complete: line.len() as u64,
            },
            writer: file,
        })
    }

    /// The session with `id`, to read. It cannot be appended to.
    pub fn open(&self, id: &str) -> Result<ReadSession, StoreError> {
        ReadSession::read(&self.existing(id)?)
    }

    /// The session with `id`, to write: held under an advisory lock until
    /// it is dropped. `Conflict` when another process holds it. A torn
    /// last line is cut off so the first append starts a whole line.
    pub fn hold(&self, id: &str) -> Result<HeldSession, StoreError> {
        HeldSession::hold(&self.existing(id)?)
    }

    fn existing(&self, id: &str) -> Result<PathBuf, StoreError> {
        if !valid_id(id) {
            return Err(StoreError::NotFound(format!(
                "`{id}` is not a session id (a lower-case UUID)"
            )));
        }
        let path = self.path(id);
        if fs::symlink_metadata(&path).is_err() {
            return Err(StoreError::NotFound(format!(
                "no session {id} in {}",
                self.dir.display()
            )));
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
            match Summary::scan(&path) {
                Ok(summary) => rows.push(summary),
                Err(err) => skipped.push(format!("{}: {err}", path.display())),
            }
        }
        rows.sort_by(|a, b| b.header.started.cmp(&a.header.started));
        Ok((rows, skipped))
    }

    /// Copy the session `id` to `to`, which must not exist.
    pub fn export(&self, id: &str, to: &Path) -> Result<ReadSession, StoreError> {
        let session = self.open(id)?;
        if fs::symlink_metadata(to).is_ok() {
            return Err(StoreError::Conflict(format!(
                "{} already exists; remove it or name another path",
                to.display()
            )));
        }
        let mut src =
            File::open(&session.path).map_err(|err| io(&session.path, "cannot read", err))?;
        let mut file = private_file()
            .create_new(true)
            .open(to)
            .map_err(|err| io(to, "cannot create", err))?;
        std::io::copy(&mut src, &mut file)
            .and_then(|_| file.sync_all())
            .map_err(|err| io(to, "cannot write", err))?;
        Ok(session)
    }

    /// Bring a session file written elsewhere into the store. A new id is
    /// copied whole; a known id is extended by the file's new tail when the
    /// stored session is a prefix of it, and refused when the two differ.
    /// Returns the session and how many entries were added.
    pub fn import(&self, from: &Path) -> Result<(HeldSession, usize), StoreError> {
        let incoming = ReadSession::read(from)?;
        let path = self.path(&incoming.header.id);
        if fs::symlink_metadata(&path).is_err() {
            let mut session = self.create(incoming.header.clone())?;
            let added = incoming.entries.len();
            session.write_lines(&incoming.entries, true)?;
            session.session.entries = incoming.entries;
            return Ok((session, added));
        }
        let mut stored = HeldSession::hold(&path)?;
        if stored.header != incoming.header
            || incoming.entries.len() < stored.entries.len()
            || incoming.entries[..stored.entries.len()] != stored.entries[..]
        {
            return Err(StoreError::Conflict(format!(
                "session {} is already in the store with a different history; nothing was written",
                incoming.header.id
            )));
        }
        let tail = &incoming.entries[stored.entries.len()..];
        stored.write_lines(tail, true)?;
        let added = tail.len();
        stored.session.entries.extend_from_slice(tail);
        Ok((stored, added))
    }
}

/// Read-only view of a session file. Exposes queries and restore, never `append`.
pub struct ReadSession {
    path: PathBuf,
    header: Header,
    entries: Vec<Entry>,
    /// Bytes of whole lines: where the next line goes.
    complete: u64,
}

/// Exclusively lock-held session handle that may append entries in place.
/// Derefs to [`ReadSession`] for all read-only queries.
pub struct HeldSession {
    session: ReadSession,
    writer: File,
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
    fn hold(path: &Path) -> Result<Self, StoreError> {
        let file = private_file()
            .read(true)
            .open(path)
            .map_err(|err| io(path, "cannot open", err))?;
        let deadline = std::time::Instant::now() + LOCK_PATIENCE;
        loop {
            if ahi_unix::try_lock_exclusive(&file).map_err(|err| io(path, "cannot lock", err))? {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(StoreError::Conflict(format!(
                    "{} is held by another process (a server or a chat)",
                    path.display()
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let session = ReadSession::read(path)?;
        file.set_len(session.complete)
            .map_err(|err| io(path, "cannot cut the torn line", err))?;
        Ok(Self {
            session,
            writer: file,
        })
    }

    /// Append `kinds` as one write with caller-supplied `timestamp`, each
    /// under the previous and the first under `parent`. Syncs data when any
    /// appended entry closes a turn (`Kind::Turn`).
    pub fn append_at(
        &mut self,
        parent: Option<u64>,
        timestamp: String,
        kinds: Vec<Kind>,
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
        let durable_boundary = new
            .iter()
            .any(|entry| matches!(entry.kind, Kind::Turn(_) | Kind::ChildTask(_)));
        debug_assert!(
            new.iter()
                .enumerate()
                .all(|(i, e)| e.seq == (first + i) as u64 + 1),
            "appended session entries must have contiguous monotonic sequence numbers"
        );
        self.write_lines(&new, durable_boundary)?;
        self.session.entries.extend(new);
        Ok(&self.session.entries[first..])
    }

    fn check_length(&self) -> Result<(), StoreError> {
        let length = self
            .writer
            .metadata()
            .map_err(|err| io(&self.session.path, "cannot stat", err))?
            .len();
        if length != self.session.complete {
            return Err(StoreError::Conflict(format!(
                "{} changed under its writer; nothing was written",
                self.session.path.display()
            )));
        }
        Ok(())
    }

    /// Confirm all preceding appends before the caller releases dependent work.
    pub fn sync_data(&self) -> Result<(), StoreError> {
        self.check_length()?;
        self.writer
            .sync_data()
            .map_err(|err| io(&self.session.path, "cannot sync", err))
    }

    fn write_lines(&mut self, entries: &[Entry], sync: bool) -> Result<(), StoreError> {
        let mut bytes = Vec::new();
        for entry in entries {
            bytes.extend_from_slice(entry.to_json().to_string().as_bytes());
            bytes.push(b'\n');
        }
        self.check_length()?;
        self.writer
            .seek(SeekFrom::End(0))
            .map_err(|err| io(&self.session.path, "cannot seek", err))?;
        self.writer
            .write_all(&bytes)
            .map_err(|err| io(&self.session.path, "cannot write", err))?;
        if sync {
            self.writer
                .sync_data()
                .map_err(|err| io(&self.session.path, "cannot sync", err))?;
        }
        self.session.complete += bytes.len() as u64;
        Ok(())
    }
}

impl ReadSession {
    /// Read any session file. A final line without its newline is a write
    /// that was cut short and is skipped; the lines before it are whole.
    pub fn read(path: &Path) -> Result<Self, StoreError> {
        let text = fs::read_to_string(path).map_err(|err| io(path, "cannot read", err))?;
        let complete = match text.rfind('\n') {
            Some(end) => &text[..=end],
            None => "",
        };
        let mut lines = complete.lines().filter(|line| !line.trim().is_empty());
        let first = lines.next().ok_or_else(|| {
            StoreError::Corrupt(format!("{}: no complete header line", path.display()))
        })?;
        let header = Header::from_json(&parse_line(path, first)?)?;
        let mut entries = Vec::new();
        for line in lines {
            let entry = Entry::from_json(&parse_line(path, line)?)?;
            let expected = entries.len() as u64 + 1;
            if entry.seq != expected {
                return Err(StoreError::Corrupt(format!(
                    "{}: entry {} is out of order (expected seq {expected})",
                    path.display(),
                    entry.seq
                )));
            }
            if entry
                .parent
                .is_some_and(|parent| parent == 0 || parent >= entry.seq)
            {
                return Err(StoreError::Corrupt(format!(
                    "{}: entry {} names a parent that is not before it",
                    path.display(),
                    entry.seq
                )));
            }
            entries.push(entry);
        }
        Ok(Self {
            path: path.to_path_buf(),
            header,
            entries,
            complete: complete.len() as u64,
        })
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
        self.entries
            .iter()
            .rev()
            .find(|entry| matches!(&entry.kind, Kind::Turn(turn) if turn.status == Status::Ok))
            .map(|entry| entry.seq)
    }

    /// Entries from `from` back to the root, in conversation order.
    pub fn path_to_root(&self, from: Option<u64>) -> Vec<&Entry> {
        let mut path = Vec::new();
        let mut next = from;
        while let Some(seq) = next {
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
        self.entries
            .iter()
            .find(|entry| matches!(&entry.kind, Kind::Turn(turn) if turn.run_id == run_id))
    }

    /// The last assistant text before the turn at `seq` on its branch: the
    /// answer that turn produced.
    pub fn answer_of(&self, seq: u64) -> Option<String> {
        let turn = self.entries.get(seq as usize - 1)?;
        self.path_to_root(turn.parent)
            .into_iter()
            .rev()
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

fn parse_line(path: &Path, line: &str) -> Result<serde_json::Value, StoreError> {
    serde_json::from_str(line)
        .map_err(|err| StoreError::Corrupt(format!("{}: not JSON: {err}", path.display())))
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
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
        result => result,
    }
}

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        match File::open(dir)?.sync_all() {
            Ok(()) => Ok(()),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn io(path: &Path, what: &str, err: std::io::Error) -> StoreError {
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
}
