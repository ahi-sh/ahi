use super::{
    normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, Workspace, INVALID,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

mod compilation;
mod hardware;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Language {
    Python,
    Rust,
    C,
    Cpp,
    Verilog,
    Systemverilog,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    language: Language,
    config: Option<String>,
    source: Option<String>,
    select: Option<String>,
    entry: Option<usize>,
    header: Option<String>,
    #[serde(default)]
    argv: Vec<String>,
    dependency_file: Option<String>,
    include_trace_file: Option<String>,
    tool_version_file: Option<String>,
    compiler_trace_file: Option<String>,
    revision_file: Option<String>,
}

pub(super) fn schema() -> ToolSchema {
    ToolSchema { name: "inspect_build_context", description: "Identify a selected build or execution context from scoped, captured evidence on the executing host. Reads configuration without running project commands.".into(),
        parameters: json!({"type":"object","additionalProperties":false,"required":["language"],"properties":{
            "language":{"type":"string","enum":["c","cpp","python","rust","verilog","systemverilog"]},
            "path":{"type":"string","description":"Workspace-relative inspection directory; nested input paths are relative to it."},
            "config":{"type":"string","description":"Compilation database, Python runtime observation JSON, or Cargo --message-format=json output."},
            "source":{"type":"string","description":"Relative translation unit, Python script, or Rust target source."},
            "select":{"type":"string","description":"Compilation database output, Cargo target name, or Python module name."},
            "entry":{"type":"integer","minimum":0,"description":"Zero-based compilation database entry index."},
            "header":{"type":"string","description":"C/C++ header name from the selected translation unit."},
            "argv":{"type":"array","items":{"type":"string"},"description":"Exact selected invocation, one argument per element. HDL reads -f file lists."},
            "dependency_file":{"type":"string","description":"Compiler-generated make dependency file for this translation unit and target."},
            "include_trace_file":{"type":"string","description":"Matching GCC or Clang -H trace. Use with dependency_file to distinguish direct and transitive includes."},
            "compiler_trace_file":{"type":"string","description":"Rust compiler invocations captured from cargo -vv on the selected build."},
            "revision_file":{"type":"string","description":"Optional scoped capture of git rev-parse --verify HEAD when Git metadata is outside path."},
            "tool_version_file":{"type":"string","description":"Captured tool version output, e.g. rustc -vV or iverilog -V."}
        }}) }
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let (path, query) = parse_query(call.arguments.clone())?;
    Ok(PreparedCall {
        tool: "inspect_build_context",
        path,
        arguments: Arguments::BuildContext(Box::new(query)),
    })
}

pub(crate) fn inspect_operator(
    directory: &Path,
    state: &crate::directories::Directories,
    query: &str,
) -> crate::Result<String> {
    let values = serde_json::from_str(query)
        .map_err(|_| crate::Error::new("expected a build-context JSON object"))?;
    let (path, query) = parse_query(values).map_err(crate::Error::new)?;
    let workspace = Workspace::open(directory, state)?;
    run(&workspace, &path, &query).map_err(crate::Error::new)
}

fn parse_query(
    mut values: serde_json::Map<String, Value>,
) -> Result<(String, Query), &'static str> {
    let path = match values.remove("path") {
        None => String::new(),
        Some(Value::String(path)) => normalize_relative_path(&path).ok_or(INVALID)?,
        _ => return Err(INVALID),
    };
    let mut query: Query = serde_json::from_value(Value::Object(values)).map_err(|_| INVALID)?;
    for path in [
        &mut query.config,
        &mut query.source,
        &mut query.dependency_file,
        &mut query.include_trace_file,
        &mut query.tool_version_file,
        &mut query.compiler_trace_file,
        &mut query.revision_file,
        &mut query.header,
    ]
    .into_iter()
    .flatten()
    {
        *path = normalize_relative_path(path)
            .filter(|p| !p.is_empty())
            .ok_or("build evidence requires relative paths inside the selected scope")?;
    }
    Ok((path, query))
}

struct Evidence<'a> {
    workspace: &'a Workspace,
    scope: &'a str,
    directory: PathBuf,
}

impl Evidence<'_> {
    fn operand(&self, absolute: &Path) -> Result<String, &'static str> {
        let below = absolute
            .strip_prefix(&self.directory)
            .map_err(|_| "evidence lies outside the authorized inspection directory")?;
        let parts: Option<Vec<_>> = below.iter().map(|part| part.to_str()).collect();
        let relative = parts
            .and_then(|parts| normalize_relative_path(&parts.join("/")))
            .ok_or("invalid evidence path inside the selected directory")?;
        Ok(if self.scope.is_empty() {
            relative
        } else {
            format!("{}/{relative}", self.scope)
        })
    }

    fn checkout_revision(&self) -> Option<String> {
        let head = self.read(".git/HEAD").ok()?;
        let Some(reference) = head.trim().strip_prefix("ref: ") else {
            return revision_id(&head);
        };
        if !reference.starts_with("refs/")
            || normalize_relative_path(reference).as_deref() != Some(reference)
        {
            return None;
        }
        if let Ok(loose) = self.read(&format!(".git/{reference}")) {
            return revision_id(&loose);
        }
        let packed = self.read(".git/packed-refs").ok()?;
        packed.lines().find_map(|line| {
            let (value, name) = line.split_once(' ')?;
            (name == reference).then(|| revision_id(value)).flatten()
        })
    }

    fn read(&self, file: &str) -> Result<String, &'static str> {
        let relative = self.operand(&self.directory.join(file))?;
        let opened = self.workspace.open_read(&relative)?;
        const LIMIT: u64 = 16 * 1024 * 1024;
        if opened.size > LIMIT {
            return Err("build evidence exceeds 16 MiB; select a smaller capture");
        }
        let mut contents = String::new();
        opened
            .file
            .take(LIMIT + 1)
            .read_to_string(&mut contents)
            .map_err(|_| "cannot read UTF-8 build evidence")?;
        if contents.len() as u64 > LIMIT {
            return Err("build evidence grew beyond the capture limit");
        }
        Ok(contents)
    }
}

fn revision_id(value: &str) -> Option<String> {
    let text = value.trim();
    (matches!(text.len(), 40 | 64) && text.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

pub(super) fn run(
    workspace: &Workspace,
    path: &str,
    query: &Query,
) -> Result<String, &'static str> {
    let directory = workspace.resolve(path)?;
    if !directory.is_dir() {
        return Err("build context path must be a directory");
    }
    let evidence = Evidence {
        workspace,
        scope: path,
        directory,
    };
    let version = query
        .tool_version_file
        .as_deref()
        .map(|path| evidence.read(path))
        .transpose()?;
    let result = match query.language {
        Language::C | Language::Cpp => compilation::inspect(&evidence, query, version.as_deref())?,
        Language::Python => python(&evidence, query)?,
        Language::Rust => rust(&evidence, query, version.as_deref())?,
        Language::Verilog | Language::Systemverilog => hardware::inspect(&evidence, query)?,
    };
    let revision = evidence.checkout_revision();
    let captured_revision = query
        .revision_file
        .as_deref()
        .map(|file| {
            revision_id(&evidence.read(file)?)
                .ok_or("revision capture must contain one hexadecimal Git object ID")
        })
        .transpose()?;
    #[cfg(unix)]
    let host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    #[cfg(not(unix))]
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
    let response = json!({"language":query.language,"execution_host":host,"inspection_directory":evidence.directory,"checkout_revision_at_inspection":revision,"captured_revision":captured_revision,"revision_file":query.revision_file,
        "configuration": query.config,"requested_argv":query.argv,"tool_version_file":query.tool_version_file,
        "tool_version":version.as_ref().and_then(|v|v.lines().next()),"context":result}).to_string();
    if response.len() > 64 * 1024 {
        return Err("selected build context exceeds 64 KiB; narrow the source or configuration");
    }
    Ok(response)
}

#[derive(Deserialize)]
struct PythonObservation {
    argv: Vec<String>,
    source: String,
    executable: String,
    version: String,
    cwd: String,
    prefix: String,
    base_prefix: String,
    search_path: Vec<String>,
    modules: std::collections::BTreeMap<String, Option<String>>,
}

fn python(evidence: &Evidence<'_>, query: &Query) -> Result<Value, &'static str> {
    let Some(config) = &query.config else {
        return Ok(
            json!({"source":query.source,"module":query.select,"missing_evidence":"Capture interpreter, cwd, sys.path and module origins from the selected script or -m invocation."}),
        );
    };
    let runtime: PythonObservation = serde_json::from_str(&evidence.read(config)?)
        .map_err(|_| "invalid Python runtime observation; see docs/BUILD_CONTEXT.md")?;
    if !query.argv.is_empty() && runtime.argv != query.argv {
        return Err("Python capture belongs to a different invocation");
    }
    use crate::tools::compilation_database::input_path;
    if input_path(Path::new(&runtime.cwd), Path::new(""))
        != input_path(&evidence.directory, Path::new(""))
    {
        return Err("Python capture belongs to a different working directory");
    }
    if query.source.as_ref().is_some_and(|file| {
        input_path(&evidence.directory, Path::new(file))
            != input_path(&evidence.directory, Path::new(&runtime.source))
    }) {
        return Err("Python capture belongs to a different source file");
    }
    let module = query
        .select
        .as_ref()
        .map(|name| {
            runtime
                .modules
                .get(name)
                .ok_or("requested module was not observed by this Python invocation")
        })
        .transpose()?;
    Ok(
        json!({"argv":runtime.argv,"interpreter":runtime.executable,"version":runtime.version,"working_directory":runtime.cwd,
        "prefix":runtime.prefix,"virtual_environment":(runtime.prefix != runtime.base_prefix).then_some(&runtime.prefix),
        "search_path":runtime.search_path,"module":query.select,"module_origin":module,"source":runtime.source,"evidence":config}),
    )
}

fn option<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter().enumerate().rev().find_map(|(i, arg)| {
        if arg == flag {
            argv.get(i + 1).map(String::as_str)
        } else {
            arg.strip_prefix(flag)?.strip_prefix('=')
        }
    })
}

fn rust(
    evidence: &Evidence<'_>,
    query: &Query,
    version: Option<&str>,
) -> Result<Value, &'static str> {
    let Some(config) = &query.config else {
        return Ok(
            json!({"missing_evidence":"Capture Cargo output using --message-format=json for the selected build."}),
        );
    };
    let capture = evidence.read(config)?;
    let select = query
        .select
        .as_deref()
        .or_else(|| option(&query.argv, "--bin"))
        .or_else(|| option(&query.argv, "--example"));
    let source = query
        .source
        .as_ref()
        .map(|name| evidence.directory.join(name));
    let mut found = None;
    for line in capture.lines().filter(|line| line.starts_with('{')) {
        let Ok(artifact) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let target = &artifact["target"];
        if artifact["reason"] != "compiler-artifact"
            || select.is_some_and(|name| target["name"] != name)
            || source
                .as_ref()
                .is_some_and(|source| target["src_path"].as_str().map(Path::new) != Some(source))
            || ["--bin", "--example", "--lib"].into_iter().any(|flag| {
                query
                    .argv
                    .iter()
                    .any(|arg| arg == flag || arg.starts_with(&format!("{flag}=")))
                    && !target["kind"].as_array().is_some_and(|kinds| {
                        kinds.iter().any(|kind| {
                            if flag == "--lib" {
                                kind.as_str().is_some_and(|kind| {
                                    matches!(
                                        kind,
                                        "lib"
                                            | "rlib"
                                            | "cdylib"
                                            | "dylib"
                                            | "staticlib"
                                            | "proc-macro"
                                    )
                                })
                            } else {
                                kind == &flag[2..]
                            }
                        })
                    })
            })
        {
            continue;
        }
        if found.is_some() {
            return Err("multiple Cargo artifacts match; select a target or source from one build");
        }
        found = Some(artifact);
    }
    let artifact =
        found.ok_or("no matching Cargo compiler-artifact; capture the selected build")?;
    let host = version.and_then(|text| text.lines().find_map(|line| line.strip_prefix("host: ")));
    let triple = option(&query.argv, "--target");
    let trace = query
        .compiler_trace_file
        .as_deref()
        .map(|p| evidence.read(p))
        .transpose()?;
    let compiler = trace
        .as_deref()
        .and_then(|text| rust_compiler_invocation(text, &artifact));
    let effective_target = compiler
        .as_ref()
        .and_then(|(_, target)| target.as_deref().or(host));
    if triple.is_some() && effective_target.is_some() && triple != effective_target {
        return Err("captured rustc target conflicts with selected Cargo invocation");
    }
    Ok(
        json!({"working_directory":evidence.directory,"package_id":artifact["package_id"],"manifest":artifact["manifest_path"],"target":artifact["target"],"profile":artifact["profile"],"features":artifact["features"],"executable":artifact["executable"],"explicit_compilation_target":triple,"compilation_target":effective_target,"compiler_path":compiler.as_ref().map(|(program,_)|program),"compiler_trace_file":query.compiler_trace_file,"compiler_host":host,"evidence":config,
        "target_evidence": if compiler.is_some() {"Target from captured rustc invocation, or captured compiler host when rustc used its default."} else if triple.is_none() {"Supply cargo -vv and rustc -vV captures to resolve an implicit compilation target."} else {"Explicit target from the supplied Cargo argv; compiler invocation not observed."}}),
    )
}

fn rust_compiler_invocation(trace: &str, artifact: &Value) -> Option<(String, Option<String>)> {
    let name = artifact["target"]["name"].as_str()?.replace('-', "_");
    let source = Path::new(artifact["target"]["src_path"].as_str()?);
    let manifest = Path::new(artifact["manifest_path"].as_str()?).parent()?;
    let mut result = None;
    for line in trace.lines() {
        let Some(command) = line
            .trim_start()
            .strip_prefix("Running `")
            .and_then(|s| s.strip_suffix('`'))
        else {
            continue;
        };
        let Some(argv) = shlex::split(command) else {
            continue;
        };
        if option(&argv, "--crate-name") != Some(name.as_str())
            || !argv.iter().any(|arg| manifest.join(arg) == source)
        {
            continue;
        }
        let driver = argv.iter().find(|arg| {
            !arg.contains('=') && Path::new(arg).file_stem().is_some_and(|n| n == "rustc")
        })?;
        let record = (driver.clone(), option(&argv, "--target").map(str::to_owned));
        if result.as_ref().is_some_and(|previous| previous != &record) {
            return None;
        }
        result = Some(record);
    }
    result
}
