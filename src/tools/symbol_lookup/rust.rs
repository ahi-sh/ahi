use super::{
    index::{analyze, UNAVAILABLE},
    Query,
};
use crate::tools::helpers::{analysis, analysis_program, Workspace};
use serde_json::json;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
const TEMP_ERROR: &str = "Rust analysis unavailable: cannot prepare temporary project";
pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let program = analysis_program(workspace.root(), "rust-analyzer").ok_or(UNAVAILABLE)?;
    let temporary = analysis::temporary_directory(workspace.root())?;
    let directory = temporary.path();
    let allowed = snapshot(workspace, scope, directory, query, cancel)?;
    if !allowed.contains(&query.file) {
        return Err("Rust analysis unavailable: requested source is absent or excluded");
    }
    let source = fs::read_to_string(directory.join("source").join(&query.file))
        .map_err(|_| "Rust analysis unavailable: source is not UTF-8")?;
    let unit = source
        .lines()
        .nth((query.line - 1) as usize)
        .and_then(|line| line.encode_utf16().nth((query.column - 1) as usize));
    if unit.is_none_or(|unit| char::from_u32(unit.into()).is_some_and(|c| c.is_whitespace())) {
        return Err("Rust analysis unavailable: no symbol at that position");
    }
    let index = analyze(&program, directory, cancel)?;
    index.lookup(scope, query, &allowed)
}

fn snapshot(
    workspace: &Workspace,
    scope: &str,
    temporary: &Path,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<HashSet<String>, &'static str> {
    let source = temporary.join("source");
    let manifest_name = if scope.is_empty() {
        "Cargo.toml".to_owned()
    } else {
        format!("{scope}/Cargo.toml")
    };
    let allowed = analysis::snapshot(
        workspace,
        scope,
        &source,
        |path| path.ends_with(".rs") || path == manifest_name,
        cancel,
    )?;
    let manifest = if allowed.contains("Cargo.toml") {
        let path = source.join("Cargo.toml");
        if path.metadata().map_err(|_| TEMP_ERROR)?.len() > 1024 * 1024 {
            return Err("Rust analysis unavailable: Cargo manifest exceeds 1 MiB");
        }
        let text = fs::read_to_string(&path).map_err(|_| TEMP_ERROR)?;
        fs::remove_file(path).map_err(|_| TEMP_ERROR)?;
        text.parse::<toml::Table>()
            .map_err(|_| "Rust analysis unavailable: invalid Cargo manifest")?
    } else {
        toml::Table::default()
    };
    let features = active_features(&manifest, query.features.as_deref())?;
    let mut cfg = target_configuration(workspace, temporary, query.target.as_deref(), cancel)?;
    cfg.extend(
        features
            .iter()
            .map(|name| format!("feature={}", json!(name))),
    );
    let package = manifest.get("package");
    let edition = match package.and_then(|pkg| pkg.get("edition")) {
        None if package.is_none() => "2021",
        None => "2015",
        Some(value) => value
            .as_str()
            .or_else(|| {
                manifest
                    .get("workspace")?
                    .get("package")?
                    .get("edition")?
                    .as_str()
            })
            .ok_or(
                "Rust analysis unavailable: inherited Cargo edition is outside the selected scope",
            )?,
    };
    if !matches!(edition, "2015" | "2018" | "2021" | "2024") {
        return Err("Rust analysis unavailable: unsupported Rust edition");
    }
    let library_name = manifest
        .get("lib")
        .and_then(|lib| lib.get("name"))
        .or_else(|| package?.get("name"))
        .and_then(toml::Value::as_str)
        .map(|name| name.replace('-', "_"));
    let library_path = manifest
        .get("lib")
        .and_then(|lib| lib.get("path"))
        .and_then(toml::Value::as_str)
        .unwrap_or(
            if manifest.is_empty() && allowed.contains("lib.rs") && !allowed.contains("src/lib.rs")
            {
                "lib.rs"
            } else {
                "src/lib.rs"
            },
        );
    let binaries = binary_paths(&manifest, &allowed, &features)?;
    let mut roots = Vec::new();
    if allowed.contains(library_path) {
        roots.push(library_path.to_owned());
    }
    roots.extend(binaries.into_iter().filter(|name| name != library_path));
    let mut crates = Vec::new();
    for root in roots {
        let library = library_name
            .as_ref()
            .filter(|_| root != library_path && allowed.contains(library_path));
        let dependencies: Vec<_> = library
            .into_iter()
            .map(|name| json!({"crate":0, "name":name}))
            .collect();
        crates.push(json!({
            "root_module": format!("source/{root}"), "edition": edition,
            "cfg": cfg, "target": query.target, "deps": dependencies,
            "source": {"include_dirs": ["source"], "exclude_dirs": []},
        }));
    }
    if crates.is_empty() {
        return Err("Rust analysis unavailable: no active library or binary crate root in the selected scope");
    }
    fs::write(
        temporary.join("rust-project.json"),
        json!({"crates": crates}).to_string(),
    )
    .map_err(|_| TEMP_ERROR)?;
    Ok(allowed)
}

fn active_features(
    manifest: &toml::Table,
    requested: Option<&[String]>,
) -> Result<BTreeSet<String>, &'static str> {
    let declared = manifest.get("features").and_then(toml::Value::as_table);
    let explicit_dependencies: HashSet<&str> = declared
        .into_iter()
        .flat_map(|map| map.values())
        .filter_map(toml::Value::as_array)
        .flatten()
        .filter_map(toml::Value::as_str)
        .filter_map(|item| item.strip_prefix("dep:"))
        .collect();
    let optional_dependency = |name: &str| {
        !explicit_dependencies.contains(name)
            && manifest
                .get("dependencies")
                .and_then(|dependencies| dependencies.get(name))
                .and_then(|dependency| dependency.get("optional"))
                .and_then(toml::Value::as_bool)
                == Some(true)
    };
    let mut pending: Vec<&str> = match requested {
        Some(names) => names.iter().map(String::as_str).collect(),
        None if declared.is_some_and(|table| table.contains_key("default")) => vec!["default"],
        None => Vec::new(),
    };
    let mut active = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if !active.insert(name) {
            continue;
        }
        let Some(dependencies) = declared.and_then(|features| features.get(name)) else {
            if optional_dependency(name) {
                continue;
            }
            return Err(
                "Rust analysis unavailable: feature is absent from the scoped Cargo manifest",
            );
        };
        for entry in dependencies
            .as_array()
            .ok_or("invalid Cargo feature declaration")?
        {
            let feature = entry.as_str().ok_or("invalid Cargo feature name")?;
            if let Some((dependency, _)) = feature.split_once('/') {
                if !dependency.ends_with('?') && optional_dependency(dependency) {
                    pending.push(dependency);
                }
            } else if !feature.starts_with("dep:") {
                pending.push(feature);
            }
        }
    }
    Ok(active.into_iter().map(str::to_owned).collect())
}

pub(super) fn toolchain(program: &Path, directory: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(directory)
        .env_clear()
        .env("PATH", directory.join("empty-bin"))
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env("MISE_AUTO_INSTALL", "0");
    for key in [
        "HOME",
        "USERPROFILE",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "SYSTEMROOT",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

fn target_configuration(
    workspace: &Workspace,
    directory: &Path,
    target: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<String>, &'static str> {
    const UNAVAILABLE: &str =
        "Rust analysis unavailable: rustc must report cfg for the selected target";
    let rustc = analysis_program(workspace.root(), "rustc").ok_or(UNAVAILABLE)?;
    let mut command = toolchain(&rustc, directory);
    command.args(["--print", "cfg"]);
    if let Some(triple) = target {
        command.args(["--target", triple]);
    }
    let (status, text) = analysis::run(command, cancel, |stdout| {
        let mut text = String::new();
        stdout
            .take(65537)
            .read_to_string(&mut text)
            .map_err(|_| UNAVAILABLE)?;
        Ok(text)
    })?;
    if !status.success()
        || text.len() > 65536
        || !text.lines().any(|cfg| cfg.starts_with("target_arch="))
    {
        return Err(UNAVAILABLE);
    }
    Ok(text.lines().map(str::to_owned).collect())
}

fn binary_paths(
    manifest: &toml::Table,
    allowed: &HashSet<String>,
    features: &BTreeSet<String>,
) -> Result<BTreeSet<String>, &'static str> {
    let autodiscover = manifest
        .get("package")
        .and_then(|pkg| pkg.get("autobins"))
        .and_then(toml::Value::as_bool)
        != Some(false);
    let mut binaries = BTreeSet::new();
    if autodiscover {
        for path in allowed {
            if path == "src/main.rs"
                || (path == "main.rs" && manifest.is_empty())
                || path.strip_prefix("src/bin/").is_some_and(|bin| {
                    !bin.contains('/') && bin.ends_with(".rs")
                        || bin
                            .strip_suffix("/main.rs")
                            .is_some_and(|sub| !sub.contains('/'))
                })
            {
                binaries.insert(path.clone());
            }
        }
    }
    for binary in manifest
        .get("bin")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        let required = binary
            .get("required-features")
            .and_then(toml::Value::as_array);
        let name = binary
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or("invalid Cargo binary target name")?;
        let inferred = [
            format!("src/bin/{name}.rs"),
            format!("src/bin/{name}/main.rs"),
            "src/main.rs".to_string(),
        ];
        let path = binary
            .get("path")
            .and_then(toml::Value::as_str)
            .or_else(|| {
                inferred
                    .iter()
                    .find(|p| allowed.contains(*p))
                    .map(String::as_str)
            });
        if let Some(path) = path {
            let path = crate::tool_policy::normalize_relative_path(path)
                .ok_or("Cargo binary path is outside the selected scope")?;
            if !allowed.contains(&path) {
                continue;
            }
            let enabled = required
                .into_iter()
                .flatten()
                .all(|value| value.as_str().is_some_and(|name| features.contains(name)));
            if enabled {
                binaries.insert(path);
            } else {
                binaries.remove(&path);
            }
        }
    }
    Ok(binaries)
}
