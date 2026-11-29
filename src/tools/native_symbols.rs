use super::helpers::{analysis, analysis_program};
use super::symbol_lookup::{Operation, Query};
use super::Workspace;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

const UNAVAILABLE: &str = "C/C++ analysis unavailable: Clang could not parse the selected translation unit. Include paths must contain all required headers inside the authorized scope, including any SDK or standard library headers";
const UNSUPPORTED: &str =
    "C/C++ analysis unavailable: the selected compilation command contains an unsupported argument";
const STAGE_ERROR: &str = "cannot stage C/C++ analysis input";
const MAX_AST_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let unit = super::compilation_database::select_unit(
        workspace,
        scope,
        query.config.as_deref().unwrap_or("compile_commands.json"),
        query.source.as_deref().unwrap_or(&query.file),
        query.select.as_deref(),
        None,
    )?;
    let language = if query.language == "cpp" { "c++" } else { "c" };
    with_ast(
        workspace,
        scope,
        &unit,
        language,
        cancel,
        |tree, files, staging| {
            let mut index = Index {
                files,
                ..Default::default()
            };
            index.collect(tree);
            index.lookup(staging, scope, query)
        },
    )
}

pub(super) fn with_ast<T>(
    workspace: &Workspace,
    scope: &str,
    unit: &super::compilation_database::CompilationUnit,
    language: &str,
    cancel: &AtomicBool,
    inspect: impl FnOnce(&Node, HashMap<PathBuf, String>, &Path) -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    let clang = analysis_program(workspace.root(), "clang")
        .ok_or("C/C++ analysis unavailable: clang is required on the operator PATH. See `ahi tools setup`.")?;
    let directory = workspace.resolve(scope)?;
    let flags = compiler_flags(
        &unit.argv,
        &unit.directory,
        &unit.source,
        workspace,
        &directory,
        language,
    )?;
    let source = &unit.source;
    let temporary = analysis::temporary_directory(workspace.root())?;
    let staging = temporary.path().join("source");
    let allowed = analysis::snapshot(
        workspace,
        scope,
        &staging,
        |path| {
            let extension = Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(
                extension.as_str(),
                "" | "c"
                    | "cc"
                    | "cpp"
                    | "cxx"
                    | "c++"
                    | "h"
                    | "hh"
                    | "hpp"
                    | "hxx"
                    | "h++"
                    | "ipp"
                    | "inc"
                    | "inl"
                    | "tpp"
            )
        },
        cancel,
    )?;

    let mut files = HashMap::new();
    let mut roots = Vec::new();
    for relative in allowed {
        let virtual_path = directory.join(&relative);
        let staged = staging.join(&relative);
        roots.push(json!({"type":"file","name":virtual_path,"external-contents":staged}));
        files.insert(virtual_path, relative);
    }
    if !files.contains_key(source) {
        return Err("C/C++ analysis unavailable: source is absent or excluded");
    }
    let overlay = temporary.path().join("filesystem.json");
    fs::write(
        &overlay,
        json!({"version":0,"fallthrough":false,"use-external-names":false,"roots":roots})
            .to_string(),
    )
    .map_err(|_| STAGE_ERROR)?;
    let mut command = Command::new(clang);
    command
        .current_dir(temporary.path())
        .env_clear()
        .args([
            "-cc1",
            "-x",
            language,
            "-fsyntax-only",
            "-ast-dump=json",
            "-ivfsoverlay",
        ])
        .arg(overlay)
        .args(flags)
        .arg(source);
    if let Some(system_root) = std::env::var_os("SYSTEMROOT") {
        command.env("SYSTEMROOT", system_root);
    }
    let (status, output) = analysis::run(command, cancel, |stdout| {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_AST_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| UNAVAILABLE)?;
        if bytes.len() as u64 > MAX_AST_BYTES {
            return Err("C/C++ analysis unavailable: translation unit index exceeds 32 MiB");
        }
        Ok(bytes)
    })?;
    if !status.success() {
        return Err(UNAVAILABLE);
    }
    let tree: Node = serde_json::from_slice(&output).map_err(|_| UNAVAILABLE)?;
    inspect(&tree, files, &staging)
}

fn compiler_flags(
    argv: &[String],
    cwd: &Path,
    source: &Path,
    workspace: &Workspace,
    scope: &Path,
    language: &str,
) -> Result<Vec<String>, &'static str> {
    let mut output = Vec::new();
    let mut tokens = argv.iter().skip(1);
    let mut source_seen = false;
    while let Some(raw) = tokens.next() {
        let arg = raw.as_str();
        if matches!(
            arg,
            "-c" | "-S" | "-g" | "-g0" | "-Wall" | "-Wextra" | "-Werror" | "-MMD" | "-MD" | "-MP"
        ) {
            continue;
        }
        if matches!(arg, "-o" | "-MF" | "-MT" | "-MQ") {
            tokens.next().ok_or(UNSUPPORTED)?;
            continue;
        }
        if arg == "-x" {
            if tokens.next().map(String::as_str) != Some(language) {
                return Err(UNSUPPORTED);
            }
            continue;
        }
        if let Some(flag) = ["-iquote", "-isystem", "-idirafter", "-I", "/I"]
            .iter()
            .find(|flag| arg.starts_with(**flag))
        {
            let operand = if arg == *flag {
                tokens.next().ok_or(UNSUPPORTED)?.as_str()
            } else {
                &arg[flag.len()..]
            };
            let path =
                super::compilation_database::scoped_path(workspace, scope, &cwd.join(operand))?;
            output.push(if *flag == "/I" {
                "-I".into()
            } else {
                (*flag).to_owned()
            });
            output.push(path.to_str().ok_or(UNSUPPORTED)?.to_owned());
            continue;
        }
        if let Some(flag) = ["-D", "-U", "/D", "/U"]
            .iter()
            .find(|flag| arg.starts_with(**flag))
        {
            let value = if arg == *flag {
                tokens.next().ok_or(UNSUPPORTED)?.as_str()
            } else {
                &arg[flag.len()..]
            };
            if !value
                .starts_with(|character: char| character.is_ascii_alphabetic() || character == '_')
                || value.chars().any(char::is_control)
            {
                return Err(UNSUPPORTED);
            }
            output.push(format!("-{}{value}", &flag[1..]));
            continue;
        }
        if matches!(arg, "-target" | "--target") || arg.starts_with("--target=") {
            let target = match arg.split_once('=') {
                Some((_, v)) => v,
                None => tokens.next().ok_or(UNSUPPORTED)?.as_str(),
            };
            if !target.starts_with(|character: char| character.is_ascii_alphanumeric())
                || !target
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err(UNSUPPORTED);
            }
            output.extend(["-triple".into(), target.into()]);
            continue;
        }
        if arg == "-ffreestanding"
            || arg.starts_with("-std=")
            || matches!(arg, "-O0" | "-O1" | "-O2" | "-O3" | "-Os" | "-Oz")
        {
            output.push(arg.to_owned());
            continue;
        }
        if !arg.starts_with('-')
            && !source_seen
            && super::compilation_database::input_path(cwd, Path::new(arg))
                == super::compilation_database::input_path(cwd, source)
        {
            source_seen = true;
            continue;
        }
        return Err(UNSUPPORTED);
    }
    if !source_seen {
        return Err(UNSUPPORTED);
    }
    Ok(output)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Node {
    pub(super) parent_decl_context_id: Option<String>,
    pub(super) mangled_name: Option<String>,
    pub(super) storage_class: Option<String>,
    pub(super) kind: String,
    pub(super) id: Option<String>,
    pub(super) name: Option<String>,
    previous_decl: Option<String>,
    referenced_decl: Option<Declaration>,
    referenced_member_decl: Option<String>,
    #[serde(default)]
    pub(super) is_implicit: bool,
    #[serde(default)]
    complete_definition: bool,
    #[serde(default)]
    pub(super) loc: Value,
    #[serde(default)]
    pub(super) range: Value,
    #[serde(default)]
    pub(super) inner: Vec<Node>,
}
#[derive(Deserialize)]
struct Declaration {
    id: String,
    name: Option<String>,
}

#[derive(Default)]
struct Index {
    files: HashMap<PathBuf, String>,
    current_file: Option<String>,
    previous: HashMap<String, String>,
    occurrences: Vec<Occurrence>,
}
struct Occurrence {
    symbol: String,
    file: String,
    offset: usize,
    bytes: usize,
    name: String,
    declaration: bool,
    definition: bool,
}

impl Index {
    fn location(&mut self, loc: &Value) -> Option<(String, usize, usize)> {
        if let Some(path) = loc.get("file").and_then(Value::as_str) {
            self.current_file = self.files.get(Path::new(path)).cloned();
        }
        Some((
            self.current_file.clone()?,
            usize::try_from(loc.get("offset")?.as_u64()?).ok()?,
            usize::try_from(loc.get("tokLen")?.as_u64()?).ok()?,
        ))
    }

    fn collect(&mut self, node: &Node) {
        let declaration = self.location(&node.loc);
        self.location(&node.range["begin"]);
        let reference = self.location(&node.range["end"]);
        if let (Some(id), Some(previous)) = (&node.id, &node.previous_decl) {
            self.previous.insert(id.clone(), previous.clone());
        }
        let occurrence = if !node.is_implicit && node.kind.ends_with("Decl") {
            declaration
                .zip(node.id.as_ref())
                .zip(node.name.as_ref())
                .map(|((loc, id), name)| {
                    let definition = node.complete_definition
                        || node.inner.iter().any(|n| n.kind == "CompoundStmt");
                    (loc, id, name, true, definition)
                })
        } else {
            let target = match node.kind.as_str() {
                "DeclRefExpr" => node
                    .referenced_decl
                    .as_ref()
                    .and_then(|d| Some((&d.id, d.name.as_ref()?))),
                "MemberExpr" => node.referenced_member_decl.as_ref().zip(node.name.as_ref()),
                _ => None,
            };
            reference
                .zip(target)
                .map(|(loc, (id, name))| (loc, id, name, false, false))
        };
        if let Some(((file, offset, bytes), symbol, name, declaration, definition)) = occurrence {
            self.occurrences.push(Occurrence {
                file,
                offset,
                bytes,
                symbol: symbol.clone(),
                name: name.clone(),
                declaration,
                definition,
            });
        }
        for child in &node.inner {
            self.collect(child);
        }
    }

    fn canonical<'a>(&'a self, mut symbol: &'a str) -> &'a str {
        while let Some(previous) = self.previous.get(symbol) {
            symbol = previous;
        }
        symbol
    }

    fn lookup(&self, staging: &Path, scope: &str, query: &Query) -> Result<String, &'static str> {
        let source = Source::open(staging, &query.file)?;
        let offset = source
            .offset(query.line, query.column)
            .ok_or("no C/C++ symbol at that position")?;
        let selected=self.occurrences.iter().filter(|item| item.file==query.file && item.offset<=offset &&
            offset<item.offset+item.bytes && source.matches(item)).min_by_key(|item|item.bytes)
            .ok_or("C/C++ analysis unavailable: no resolved symbol at that position in the selected translation unit")?;
        let symbol = self.canonical(&selected.symbol);
        let mut sources = HashMap::from([(query.file.clone(), source)]);
        let mut locations = BTreeSet::new();
        let mut definitions = BTreeSet::new();
        for item in &self.occurrences {
            if item.declaration != matches!(query.operation, Operation::Definition)
                || self.canonical(&item.symbol) != symbol
            {
                continue;
            }
            let source = match sources.entry(item.file.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(Source::open(staging, &item.file)?)
                }
            };
            if !source.matches(item) {
                continue;
            }
            let (line, column) = source.position(item.offset);
            let (_, end) = source.position(item.offset + item.bytes);
            let location = (&item.file, line, column, end);
            locations.insert(location);
            if item.definition {
                definitions.insert(location);
            }
        }
        if !definitions.is_empty() {
            locations = definitions;
        }
        if locations.is_empty() {
            return match query.operation {
                Operation::Definition => Err(
                    "C/C++ analysis unavailable: no declaration in the selected translation unit",
                ),
                Operation::References => Ok("[no references in selected translation unit]".into()),
            };
        }
        let mut output = String::new();
        for (i, (file, line, column, end)) in locations.into_iter().enumerate() {
            let prefix = if scope.is_empty() {
                String::new()
            } else {
                format!("{scope}/")
            };
            let row = format!("{prefix}{file}:{line}:{column}-{line}:{end}\n");
            if i >= query.limit
                || output.len() + row.len() + 32 > super::search_files::MAX_OUTPUT_BYTES
            {
                output.push_str("[additional locations omitted]");
                break;
            }
            output.push_str(&row);
        }
        Ok(output.trim_end().to_owned())
    }
}

struct Source {
    text: String,
    lines: Vec<usize>,
}
impl Source {
    fn open(staging: &Path, file: &str) -> Result<Self, &'static str> {
        let text = fs::read_to_string(staging.join(file))
            .map_err(|_| "C/C++ analysis unavailable: source must be UTF-8")?;
        let lines = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(offset, _)| offset + 1))
            .collect();
        Ok(Self { text, lines })
    }
    fn matches(&self, item: &Occurrence) -> bool {
        self.text.get(item.offset..item.offset + item.bytes) == Some(item.name.as_str())
    }
    fn position(&self, offset: usize) -> (usize, usize) {
        let line = self.lines.partition_point(|&start| start <= offset);
        (
            line,
            self.text[self.lines[line - 1]..offset]
                .encode_utf16()
                .count()
                + 1,
        )
    }
    fn offset(&self, line: u32, column: u32) -> Option<usize> {
        let start = *self.lines.get((line - 1) as usize)?;
        let mut units = 0;
        for (offset, c) in self.text[start..].split('\n').next()?.char_indices() {
            if units == column - 1 {
                return Some(start + offset);
            }
            units += c.len_utf16() as u32;
        }
        None
    }
}
