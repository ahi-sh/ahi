use super::{Operation, Query};
use crate::tools::helpers::analysis;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const MAX_INDEX_BYTES: u64 = 128 * 1024 * 1024;
pub(super) const UNAVAILABLE: &str = "Rust analysis unavailable: a working rust-analyzer with the lsif command is required on the operator PATH. See `ahi tools setup`.";
const INVALID_INDEX: &str = "Rust analysis unavailable: invalid rust-analyzer index";
pub(super) fn analyze(
    program: &Path,
    directory: &Path,
    cancel: &AtomicBool,
) -> Result<Index, &'static str> {
    let mut command = super::rust::toolchain(program, directory);
    command.args(["lsif", "--num-threads", "1", "."]);
    let (status, index) = analysis::run(command, cancel, read_index)?;
    if !status.success() || index.documents.is_empty() {
        return Err(UNAVAILABLE);
    }
    Ok(index)
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
struct Position {
    line: u32,
    character: u32,
}

#[derive(Default)]
struct Range {
    start: Position,
    end: Position,
    document: Option<u64>,
    symbol: Option<u64>,
    role: Option<Operation>,
}

#[derive(Default)]
pub(super) struct Index {
    project_uri: String,
    documents: HashMap<u64, String>,
    ranges: HashMap<u64, Range>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: u64,
    label: String,
    #[serde(default)]
    project_root: String,
    uri: Option<String>,
    start: Option<Position>,
    end: Option<Position>,
    out_v: Option<u64>,
    in_v: Option<u64>,
    #[serde(default)]
    in_vs: Vec<u64>,
    property: Option<String>,
}

fn read_index(output: impl Read) -> Result<Index, &'static str> {
    let mut reader = BufReader::new(output.take(MAX_INDEX_BYTES + 1));
    let mut index = Index::default();
    let mut definitions = HashSet::new();
    let mut line = Vec::new();
    let mut bytes = 0_u64;
    loop {
        line.clear();
        let length = reader
            .by_ref()
            .take(4 * 1024 * 1024 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| INVALID_INDEX)?;
        if length == 0 {
            return Ok(index);
        }
        bytes += length as u64;
        if length > 4 * 1024 * 1024 || bytes > MAX_INDEX_BYTES {
            return Err("Rust analysis index limit reached; narrow the crate directory");
        }
        let record: Record = serde_json::from_slice(&line).map_err(|_| INVALID_INDEX)?;
        match record.label.as_str() {
            "definitionResult" => {
                definitions.insert(record.id);
            }
            "metaData" => {
                index.project_uri = format!("{}/source/", record.project_root.trim_end_matches('/'))
            }
            "document" => {
                if let Some(relative) = record
                    .uri
                    .as_deref()
                    .and_then(|uri| uri.strip_prefix(&index.project_uri))
                {
                    let relative = percent_encoding::percent_decode_str(relative)
                        .decode_utf8()
                        .map_err(|_| INVALID_INDEX)?;
                    index.documents.insert(record.id, relative.into_owned());
                }
            }
            "range" => {
                index.ranges.insert(
                    record.id,
                    Range {
                        start: record.start.ok_or(INVALID_INDEX)?,
                        end: record.end.ok_or(INVALID_INDEX)?,
                        ..Range::default()
                    },
                );
            }
            "next" => {
                if let Some(range) = record.out_v.and_then(|id| index.ranges.get_mut(&id)) {
                    range.symbol = record.in_v;
                }
            }
            "contains" => {
                for range in record.in_vs {
                    if let Some(range) = index.ranges.get_mut(&range) {
                        range.document = record.out_v;
                    }
                }
            }
            "item" => {
                let role = match record.property.as_deref() {
                    Some("definitions") => Operation::Definition,
                    Some("references") => Operation::References,
                    None if record.out_v.is_some_and(|id| definitions.contains(&id)) => {
                        Operation::Definition
                    }
                    _ => continue,
                };
                for range in record.in_vs {
                    if let Some(range) = index.ranges.get_mut(&range) {
                        range.role = Some(role.clone());
                    }
                }
            }
            _ => {}
        }
    }
}

impl Index {
    pub(super) fn lookup(
        &self,
        scope: &str,
        query: &Query,
        allowed: &HashSet<String>,
    ) -> Result<String, &'static str> {
        let document = self
            .documents
            .iter()
            .find(|(_, file)| **file == query.file)
            .map(|(id, _)| *id)
            .ok_or("Rust analysis unavailable: source is outside the crate module graph")?;
        let position = Position {
            line: query.line - 1,
            character: query.column - 1,
        };
        let symbol = self
            .ranges
            .values()
            .filter(|range| {
                range.document == Some(document)
                    && range.start.line == range.end.line
                    && range.start <= position
                    && position < range.end
            })
            .min_by_key(|range| range.end.character - range.start.character)
            .and_then(|range| range.symbol)
            .ok_or("Rust analysis unavailable: no resolved symbol at that position")?;
        let locations: BTreeSet<_> = self
            .ranges
            .values()
            .filter_map(|range| {
                if range.symbol != Some(symbol) || range.role.as_ref() != Some(&query.operation) {
                    return None;
                }
                let file = self.documents.get(&range.document?)?;
                allowed
                    .contains(file)
                    .then_some((file, range.start, range.end))
            })
            .collect();
        if locations.is_empty() {
            return match query.operation {
                Operation::Definition => {
                    Err("Rust analysis unavailable: no definition in the indexed source")
                }
                Operation::References => Ok("[no references in indexed source]".into()),
            };
        }
        let mut output = String::new();
        for (i, (file, start, end)) in locations.into_iter().enumerate() {
            let path = if scope.is_empty() {
                file.clone()
            } else {
                format!("{scope}/{file}")
            };
            let row = format!(
                "{path}:{}:{}-{}:{}\n",
                start.line + 1,
                start.character + 1,
                end.line + 1,
                end.character + 1
            );
            if i >= query.limit
                || output.len() + row.len() + 32 > crate::tools::search_files::MAX_OUTPUT_BYTES
            {
                output.push_str("[additional locations omitted]");
                break;
            }
            output.push_str(&row);
        }
        Ok(output.trim_end().to_owned())
    }
}
