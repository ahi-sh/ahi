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
    select_record(workspace, scope, database, Some(source), output, entry)
}

pub(super) fn select_record(
    workspace: &Workspace,
    scope: &str,
    database: &str,
    source: Option<&str>,
    output: Option<&str>,
    entry: Option<usize>,
) -> Result<CompilationUnit, &'static str> {
    let mut unit = find_record(workspace, scope, database, source, output, entry)?;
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
    find_record(workspace, scope, database, Some(source), output, entry)
}

fn find_record(
    workspace: &Workspace,
    scope: &str,
    database: &str,
    source: Option<&str>,
    output: Option<&str>,
    entry: Option<usize>,
) -> Result<CompilationUnit, &'static str> {
    let directory = workspace.resolve(scope)?;
    let records = load_records(workspace, scope, database)?;
    let source = source.map(|path| input_path(&directory, Path::new(path)));
    let mut selected = None;
    for (index, record) in records.into_iter().enumerate() {
        if entry.is_some_and(|selected| selected != index) {
            continue;
        }
        if !record.directory.is_absolute() {
            return Err("compilation database requires an absolute working directory");
        }
        let record_source = input_path(&record.directory, &record.file);
        if source
            .as_ref()
            .is_some_and(|wanted| wanted != &record_source)
        {
            continue;
        }
        let unit = record.unit(index)?;
        if output.is_some_and(|wanted| {
            unit.output != Some(input_path(&unit.directory, Path::new(wanted)))
        }) {
            continue;
        }
        if selected.is_some() {
            return Err("multiple compilation database entries match; select an exact output");
        }
        selected = Some(unit);
    }
    selected.ok_or("no compilation database entry matches this source and selection")
}

fn load_records(
    workspace: &Workspace,
    scope: &str,
    database: &str,
) -> Result<Vec<Entry>, &'static str> {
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
    serde_json::from_slice(&bytes).map_err(|_| "invalid JSON compilation database")
}

impl Entry {
    fn unit(self, index: usize) -> Result<CompilationUnit, &'static str> {
        let argv = match (self.arguments, self.command) {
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
        let destination = self
            .output
            .as_deref()
            .or_else(|| {
                argv.windows(2)
                    .rev()
                    .find(|pair| pair[0] == "-o")
                    .map(|p| p[1].as_str())
            })
            .map(|path| input_path(&self.directory, Path::new(path)));
        Ok(CompilationUnit {
            directory: input_path(&self.directory, Path::new("")),
            source: input_path(&self.directory, &self.file),
            argv,
            entry: index,
            output: destination,
        })
    }
}

pub(super) fn linked_objects(
    workspace: &Workspace,
    scope: &str,
    database: &str,
    inputs: &[PathBuf],
    source: Option<&str>,
    entry: Option<usize>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<CompilationUnit>, &'static str> {
    let directory = workspace.resolve(scope)?;
    let records = load_records(workspace, scope, database)?;
    let mut matches = std::collections::HashMap::new();
    let source = source.map(|path| input_path(&directory, Path::new(path)));
    let wanted: std::collections::HashSet<_> = inputs.iter().collect();
    for (index, record) in records.into_iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("analysis cancelled");
        }
        if !record.directory.is_absolute() {
            return Err("compilation database requires an absolute working directory");
        }
        if entry.is_some_and(|wanted| wanted != index)
            || source
                .as_ref()
                .is_some_and(|wanted| input_path(&record.directory, &record.file) != *wanted)
        {
            continue;
        }
        let mut unit = record.unit(index)?;
        let Some(output) = unit.output.as_ref() else {
            continue;
        };
        if !wanted.contains(output) {
            continue;
        }
        if !unit.emits_object(output) {
            return Err(
                "Linked operand has no matching compiler-emitted object in its compilation record",
            );
        }
        unit.source = scoped_path(workspace, &directory, &unit.source)?;
        unit.directory = scoped_path(workspace, &directory, &unit.directory)?;
        if matches.insert(output.clone(), unit).is_some() {
            return Err("Several compilation records produce the same linked object");
        }
    }
    if source.is_some() || entry.is_some() {
        return match matches.len() {
            1 => Ok(matches.into_values().collect()),
            0 => Err(
                "Selected translation unit has no compiler-emitted object among the linker inputs",
            ),
            _ => Err("Several linked objects match this translation unit; select its record index"),
        };
    }
    inputs.iter().map(|input|{
        matches.remove(input).ok_or("Unresolved linker operand: no unique compilation record for this object or library")
    }).collect()
}

impl CompilationUnit {
    fn emits_object(&self, path: &Path) -> bool {
        self.argv.iter().any(|arg| arg == "-c")
            && self.argv.windows(2).any(|pair| {
                pair[0] == "-o" && input_path(&self.directory, Path::new(&pair[1])) == path
            })
    }
}
