use crate::tools::helpers::{walk, Workspace};
use crate::tools::symbol_lookup::{Operation, Query};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const INDEX_REQUIRED:&str="HDL semantic analysis requires a selected Verilator --json-only build. Pass its .tree.json as config and place the paired .tree.meta.json beside it.";
const BAD_INDEX: &str = "invalid or unsupported Verilator tree or metadata";
const STALE:&str="HDL source location does not match the selected index; regenerate the Verilator tree and metadata";
const LIMIT: u64 = 64 * 1024 * 1024;

fn scoped(scope: &str, file: &str) -> String {
    if scope.is_empty() {
        file.to_owned()
    } else {
        format!("{scope}/{file}")
    }
}
fn read(work: &Workspace, path: &str, budget: &mut u64) -> Result<String, &'static str> {
    let opened = work.open_read(path)?;
    if opened.size > *budget {
        return Err("HDL analysis exceeds the input budget");
    }
    let mut text = String::new();
    opened
        .file
        .take(*budget + 1)
        .read_to_string(&mut text)
        .map_err(|_| "HDL analysis requires UTF-8 input")?;
    *budget = budget
        .checked_sub(text.len() as u64)
        .ok_or("HDL analysis exceeds the input budget")?;
    Ok(text)
}
type Position = (u32, u32);
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::tools) struct Location {
    pub(in crate::tools) file: String,
    pub(in crate::tools) start: Position,
    end: Position,
}
impl Location {
    fn display(&self) -> String {
        format!(
            "{}:{}:{}-{}:{}",
            self.file, self.start.0, self.start.1, self.end.0, self.end.1
        )
    }
}
struct Index {
    ports: Vec<Port>,
}
struct Port {
    identity: String,
    location: Location,
    declaration: bool,
}
pub(in crate::tools) struct Sources<'a> {
    work: &'a Workspace,
    allowed: HashSet<String>,
    files: HashMap<String, String>,
    sources: HashMap<String, (String, Vec<usize>)>,
    budget: u64,
}
impl<'a> Sources<'a> {
    pub(in crate::tools) fn open(
        work: &'a Workspace,
        scope: &str,
        config: Option<&str>,
    ) -> Result<(Value, Self), &'static str> {
        let config = config.ok_or(INDEX_REQUIRED)?;
        let meta = format!(
            "{}.tree.meta.json",
            config.strip_suffix(".tree.json").ok_or(INDEX_REQUIRED)?
        );
        let mut budget = LIMIT;
        let metadata: Value =
            serde_json::from_str(&read(work, &scoped(scope, &meta), &mut budget)?)
                .map_err(|_| BAD_INDEX)?;
        let tree: Value = serde_json::from_str(&read(work, &scoped(scope, config), &mut budget)?)
            .map_err(|_| BAD_INDEX)?;
        if tree["type"] != "NETLIST" {
            return Err(BAD_INDEX);
        }
        let root = work.resolve(scope)?;
        let paths = walk::walk(work, &root, scope)?;
        let mut sources = Sources {
            work,
            allowed: paths.files().map(str::to_owned).collect(),
            files: HashMap::new(),
            sources: HashMap::new(),
            budget,
        };
        for (key, record) in metadata["files"].as_object().ok_or(BAD_INDEX)? {
            let Some(real) = record["realpath"].as_str() else {
                continue;
            };
            if let Some(path) = Path::new(real)
                .strip_prefix(&root)
                .ok()
                .and_then(Path::to_str)
            {
                let portable = path.replace(std::path::MAIN_SEPARATOR, "/");
                if let Some(relative) = crate::tool_policy::normalize_relative_path(&portable) {
                    sources.files.insert(key.clone(), scoped(scope, &relative));
                }
            }
        }
        Ok((tree, sources))
    }
}

impl Sources<'_> {
    pub(in crate::tools) fn location(
        &mut self,
        raw: &str,
        name: &str,
    ) -> Result<Option<Location>, &'static str> {
        let mut fields = raw.split(',');
        let Some(path) = fields.next().and_then(|key| self.files.get(key)) else {
            return Ok(None);
        };
        if !self.allowed.contains(path) {
            return Ok(None);
        }
        let parse = |field: Option<&str>| -> Option<(usize, usize)> {
            let (a, b) = field?.split_once(':')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        };
        let (line, col) = parse(fields.next()).ok_or(BAD_INDEX)?;
        let (end_line, end_col) = parse(fields.next()).ok_or(BAD_INDEX)?;
        if line != end_line {
            return Err(BAD_INDEX);
        }
        if !self.sources.contains_key(path) {
            let text = read(self.work, path, &mut self.budget)?;
            let starts = std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                .collect();
            self.sources.insert(path.clone(), (text, starts));
        }
        let (source, starts) = &self.sources[path];
        let base = *starts
            .get(line.checked_sub(1).ok_or(BAD_INDEX)?)
            .ok_or(STALE)?;
        let text = &source[base..starts.get(line).copied().unwrap_or(source.len())];
        let start = col.checked_sub(1).ok_or(BAD_INDEX)?;
        let end = end_col.checked_sub(1).ok_or(BAD_INDEX)?;
        let spelling = text.get(start..end).ok_or(STALE)?;
        if spelling.trim_start_matches('\\') != name {
            return Ok(None);
        }
        let position = |byte| -> Option<Position> {
            Some((
                line.try_into().ok()?,
                (text.get(..byte)?.encode_utf16().count() + 1)
                    .try_into()
                    .ok()?,
            ))
        };
        Ok(Some(Location {
            file: path.clone(),
            start: position(start).ok_or(STALE)?,
            end: position(end).ok_or(STALE)?,
        }))
    }
}

impl Index {
    fn load(
        work: &Workspace,
        scope: &str,
        config: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<Self, &'static str> {
        let (tree, mut sources) = Sources::open(work, scope, config)?;
        let mut index = Index { ports: Vec::new() };
        let mut pending = vec![&tree];
        while let Some(node) = pending.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err("HDL analysis cancelled");
            }
            let Some(object) = node.as_object() else {
                continue;
            };
            let field = |key| object.get(key).and_then(Value::as_str).unwrap_or("");
            let kind = field("type");
            if kind == "PIN"
                || (kind == "VAR" && !field("direction").is_empty() && field("direction") != "NONE")
            {
                let name = object
                    .get("origName")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| field("name"));
                let declaration = kind == "VAR";
                let identity = field(if declaration { "addr" } else { "modVarp" });
                if !identity.is_empty() && (declaration || node["svDotName"] == true) {
                    if let Some(location) = sources.location(field("loc"), name)? {
                        index.ports.push(Port {
                            identity: identity.into(),
                            location,
                            declaration,
                        });
                    }
                }
            }
            for list in object.values().filter_map(Value::as_array) {
                pending.extend(list.iter().rev());
            }
        }
        Ok(index)
    }
}

pub(in crate::tools) fn lookup(
    work: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let index = Index::load(work, scope, query.config.as_deref(), cancel)?;
    let file = scoped(scope, &query.file);
    let position = (query.line, query.column);
    let keys: BTreeSet<_> = index
        .ports
        .iter()
        .filter(|port| {
            port.location.file == file
                && port.location.start <= position
                && position < port.location.end
        })
        .map(|port| &port.identity)
        .collect();
    if keys.is_empty() {
        return Err("no indexed named port at this position in the selected Verilator build");
    }
    let definitions = matches!(query.operation, Operation::Definition);
    let locations: BTreeSet<_> = index
        .ports
        .iter()
        .filter(|port| keys.contains(&port.identity) && port.declaration == definitions)
        .map(|port| &port.location)
        .collect();
    let mut lines = Vec::new();
    let mut bytes = 0;
    for loc in locations.iter().take(query.limit) {
        let line = loc.display();
        if bytes + line.len() + 32 > 65536 {
            break;
        }
        bytes += line.len() + 1;
        lines.push(line);
    }
    if lines.is_empty() {
        return Ok("[no matching locations in indexed source]".into());
    }
    if locations.len() > lines.len() {
        lines.push("[more locations omitted]".into());
    }
    Ok(lines.join("\n"))
}
