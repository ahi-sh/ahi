use super::{normalize_relative_path, Workspace};
use serde::Deserialize;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[derive(Deserialize)]
struct Entry {
    directory: PathBuf,
    file: PathBuf,
    command: Option<String>,
    arguments: Option<Vec<String>>,
    output: Option<String>,
}

pub(super) struct CompilationUnit {
    pub(super) directory: PathBuf,
    pub(super) source: PathBuf,
    pub(super) argv: Vec<String>,
    pub(super) entry: usize,
    pub(super) output: Option<PathBuf>,
}

pub(super) fn input_path(directory: &Path, path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in directory.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            #[cfg(windows)]
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::VerbatimDisk(drive) => {
                    result.push(format!("{}:", char::from(drive)))
                }
                std::path::Prefix::VerbatimUNC(server, share) => {
                    let mut base = std::ffi::OsString::from(r"\\");
                    base.push(server);
                    base.push(r"\");
                    base.push(share);
                    result.push(base);
                }
                _ => result.push(component.as_os_str()),
            },
            _ => result.push(component.as_os_str()),
        }
    }
    result
}

pub(super) fn scoped_path(
    workspace: &Workspace,
    scope: &Path,
    path: &Path,
) -> Result<PathBuf, &'static str> {
    let path = input_path(scope, path);
    let scope = input_path(scope, Path::new(""));
    if !path.starts_with(&scope) {
        return Err("compilation database input lies outside the authorized inspection directory");
    }
    let root = input_path(workspace.root(), Path::new(""));
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "invalid compilation database input")?;
    let parts: Option<Vec<_>> = relative.iter().map(|part| part.to_str()).collect();
    let operand = parts
        .and_then(|parts| normalize_relative_path(&parts.join("/")))
        .ok_or("invalid compilation database input")?;
    workspace.resolve(&operand)
}

pub(super) fn select_unit(
    workspace: &Workspace,
    scope: &str,
    database: &str,
    source: &str,
    output: Option<&str>,
    entry: Option<usize>,
) -> Result<CompilationUnit, &'static str> {
    let mut unit = find_entry(workspace, scope, database, source, output, entry)?;
    let directory = workspace.resolve(scope)?;
    unit.directory = scoped_path(workspace, &directory, &unit.directory)?;
    unit.source = scoped_path(workspace, &directory, &unit.source)?;
    Ok(unit)
}

pub(super) fn find_entry(
    workspace: &Workspace,
    scope: &str,
    database: &str,
    source: &str,
    output: Option<&str>,
    entry: Option<usize>,
) -> Result<CompilationUnit, &'static str> {
    let directory = workspace.resolve(scope)?;
    let name = normalize_relative_path(database)
        .filter(|path| !path.is_empty())
        .ok_or("invalid compilation database path")?;
    let operand = if scope.is_empty() {
        name
    } else {
        format!("{scope}/{name}")
    };
    let opened = workspace.open_read(&operand)?;
    const LIMIT: u64 = 16 * 1024 * 1024;
    if opened.size > LIMIT {
        return Err("compilation database exceeds 16 MiB");
    }
    let mut bytes = Vec::new();
    opened
        .file
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read compilation database")?;
    if bytes.len() as u64 > LIMIT {
        return Err("compilation database exceeds 16 MiB");
    }
    let records: Vec<Entry> =
        serde_json::from_slice(&bytes).map_err(|_| "invalid JSON compilation database")?;
    let source = input_path(&directory, Path::new(source));
    let mut selected = None;
    for (index, record) in records.into_iter().enumerate() {
        if entry.is_some_and(|selected| selected != index) {
            continue;
        }
        if !record.directory.is_absolute() {
            return Err("compilation database requires an absolute working directory");
        }
        if input_path(&record.directory, &record.file) != source {
            continue;
        }
        let argv = match (record.arguments, record.command) {
            (Some(args), _) => args,
            #[cfg(not(windows))]
            (None, Some(command)) => shlex::split(&command)
                .ok_or("invalid compilation command quoting; supply an arguments array")?,
            #[cfg(windows)]
            (None, Some(_)) => {
                return Err(
                    "supply a compilation database arguments array for Windows command quoting",
                )
            }
            _ => return Err("compilation database entry has no command"),
        };
        if argv.is_empty() {
            return Err("empty compilation command");
        }
        let destination = record
            .output
            .as_deref()
            .or_else(|| {
                argv.windows(2)
                    .rev()
                    .find(|pair| pair[0] == "-o")
                    .map(|p| p[1].as_str())
            })
            .map(|path| input_path(&record.directory, Path::new(path)));
        if output.is_some_and(|wanted| {
            destination != Some(input_path(&record.directory, Path::new(wanted)))
        }) {
            continue;
        }
        if selected.is_some() {
            return Err("multiple compilation database entries match; select an exact output");
        }
        selected = Some(CompilationUnit {
            directory: input_path(&record.directory, Path::new("")),
            source: source.clone(),
            argv,
            entry: index,
            output: destination,
        });
    }
    selected.ok_or("no compilation database entry matches this source and selection")
}
