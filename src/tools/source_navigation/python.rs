use super::{evidence_path, read_source, OutlineReport, Query, Value, Workspace};
use crate::tools::helpers::{analysis, analysis_program};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap, fs, io::Read, path::Path, process::Command, sync::atomic::AtomicBool,
};

#[derive(Deserialize)]
struct Manifest {
    project: Project,
}

#[derive(Deserialize)]
struct Project {
    scripts: BTreeMap<String, toml::Spanned<String>>,
}

fn module_source(
    workspace: &Workspace,
    scope: &str,
    module: &str,
    executable: bool,
    project: &Path,
) -> Result<String, &'static str> {
    if module
        .split('.')
        .any(|word| word.is_empty() || !word.chars().all(|c| c == '_' || c.is_alphanumeric()))
    {
        return Err("invalid Python module name");
    }
    let name = module.replace('.', "/");
    let entry = if executable {
        "__main__.py"
    } else {
        "__init__.py"
    };
    let mut candidates = Vec::new();
    let prefixes: &[&str] = if executable { &[""] } else { &["", "src"] };
    for prefix in prefixes {
        for suffix in [format!("{name}.py"), format!("{name}/{entry}")] {
            let path = project.join(prefix).join(suffix);
            let relative = path
                .to_str()
                .ok_or("invalid Python source path")?
                .replace('\\', "/");
            if read_source(workspace, scope, &relative).is_ok() {
                candidates.push(relative);
            }
        }
    }
    match candidates.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err("Python module source unavailable under this inspection directory"),
        _ => Err("ambiguous Python module locations; inspect the selected interpreter context"),
    }
}

fn entry_source(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    steps: &mut Vec<Value>,
) -> Result<(String, Option<String>), &'static str> {
    let symbol = query.symbol.clone();
    if !query.argv.is_empty() {
        steps.push(json!({"kind":"invocation","argv":query.argv}));
    }
    let mut args = query.argv.as_slice();
    if matches!(args, [uv, run, ..] if uv == "uv" && run == "run") {
        args = &args[2..];
    }
    let command_name = args
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let python = command_name.strip_suffix(".exe").unwrap_or(command_name);
    let python = python
        .strip_prefix("python")
        .is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'));
    let requested_source = if python {
        match args.get(1).map(String::as_str) {
            Some("-m") => Some(module_source(
                workspace,
                scope,
                args.get(2).ok_or("Python -m requires a module")?,
                true,
                Path::new(""),
            )?),
            Some(script) if !script.starts_with('-') && script.ends_with(".py") => {
                Some(script.to_owned())
            }
            _ => return Err("select a Python script or python -m MODULE invocation"),
        }
    } else if args.first().is_some_and(|name| name.ends_with(".py")) {
        args.first().cloned()
    } else {
        None
    };
    if let Some(path) = requested_source {
        let path = crate::tool_policy::normalize_relative_path(&path)
            .ok_or("invalid invocation path below the inspection directory")?;
        if query.source.as_ref().is_some_and(|source| source != &path) {
            return Err("selected Python source conflicts with the invocation");
        }
        return Ok((path, symbol));
    }
    if args.is_empty() {
        if let Some(path) = &query.source {
            return Ok((path.clone(), symbol));
        }
    }
    let name = query
        .select
        .as_deref()
        .or_else(|| args.first().map(|_| command_name))
        .ok_or("select a Python source, -m invocation or console script")?;
    if !args.is_empty() && command_name != name {
        return Err("selected console script conflicts with the invocation");
    }
    let config = query.config.as_deref().unwrap_or("pyproject.toml");
    let text = read_source(workspace, scope, config)?;
    let manifest: Manifest =
        toml::from_str(&text).map_err(|_| "expected a pyproject.toml with project.scripts")?;
    let target = manifest
        .project
        .scripts
        .get(name)
        .ok_or("no matching project.scripts entry")?;
    let (module, callable) = target
        .get_ref()
        .split_once(':')
        .ok_or("console script does not name a callable")?;
    if symbol.as_deref().is_some_and(|symbol| symbol != callable) {
        return Err("selected Python symbol conflicts with the console script");
    }
    let line = text[..target.span().start]
        .bytes()
        .filter(|&byte| byte == b'\n')
        .count()
        + 1;
    steps.push(json!({"kind":"console script","path":evidence_path(scope,config),"line":line,"key":format!("project.scripts.{name}"),"target":target.get_ref()}));
    let project = Path::new(config).parent().unwrap_or(Path::new(""));
    let source = module_source(workspace, scope, module, false, project)?;
    if query.source.as_ref().is_some_and(|path| path != &source) {
        return Err("selected Python source conflicts with the console script");
    }
    Ok((source, Some(callable.to_owned())))
}

pub(super) fn outline(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    filter_symbol: Option<&str>,
    cancel: &AtomicBool,
) -> Result<OutlineReport, &'static str> {
    let val = run_python(workspace, scope, query, true, filter_symbol, cancel)?;
    serde_json::from_value(val).map_err(|_| "invalid Python outline result")
}

pub(super) fn trace_entry(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<Value, &'static str> {
    run_python(workspace, scope, query, false, None, cancel)
}

fn run_python(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    outline: bool,
    filter_symbol: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Value, &'static str> {
    let mut steps = Vec::new();
    let (source, symbol) = if outline {
        (query.source.clone().ok_or("outline requires source")?, None)
    } else {
        entry_source(workspace, scope, query, &mut steps)?
    };
    let contents = read_source(workspace, scope, &source)?;
    let program = analysis_program(workspace.root(), "python3")
        .or_else(|| analysis_program(workspace.root(), "python"))
        .ok_or("Python source navigation requires an operator Python interpreter")?;
    let temp = analysis::temporary_directory(workspace.root())?;
    let input = temp.path().join("navigation.json");
    fs::write(&input, json!({"path":evidence_path(scope,&source),"source":contents,"symbol":symbol,"filter_symbol":filter_symbol,"outline":outline,"offset":query.offset.map_or(1,|value|value.get()),"steps":steps}).to_string()).map_err(|_|"cannot stage Python source")?;
    let mut command = Command::new(program);
    command
        .current_dir(temp.path())
        .env_clear()
        .args(["-I", "-S", "-B", "-c", include_str!("python_outline.py")])
        .arg(input);
    if let Some(system) = std::env::var_os("SYSTEMROOT") {
        command.env("SYSTEMROOT", system);
    }
    let (status, result) = analysis::run(command, cancel, |out| {
        let mut data = Vec::new();
        out.take(64 * 1024 + 1)
            .read_to_end(&mut data)
            .map_err(|_| "cannot read Python navigation results")?;
        if data.len() > 64 * 1024 {
            return Err("Python entry trace exceeds 64 KiB; select a narrower symbol");
        }
        Ok(data)
    })?;
    if status.code() == Some(3) {
        return Err("one Python declaration exceeds the 64 KiB outline page");
    }
    if !status.success() {
        return Err("Python source navigation unavailable; check syntax and interpreter version");
    }
    serde_json::from_slice(&result).map_err(|_| "invalid Python navigation result")
}
