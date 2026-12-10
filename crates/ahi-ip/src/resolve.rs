//! Topological DAG resolution, feature propagation, SystemVerilog global-namespace
//! collision guard, and package import-order verification.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ahi_tools_hdl::sv::{scan_sv_source, SvUnitKind};
use serde::{Deserialize, Serialize};

use crate::lockfile::compute_file_sha256;
use crate::manifest::{IpManifest, MANIFEST_NAME};
use crate::IpError;

/// Role of a resolved source or constraint file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceRole {
    Package,
    Interface,
    Rtl,
    SimOnly,
    Formal,
    ConstraintVivado,
    ConstraintQuartus,
    ConstraintYosys,
    ConstraintSdc,
}

/// One resolved file belonging to a core in the dependency DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedFile {
    pub core: String,
    pub role: SourceRole,
    /// Relative path inside the core directory (POSIX forward slashes).
    pub core_rel_path: String,
    /// Path relative to the root manifest directory when inside it, otherwise canonical path.
    pub display_path: String,
    /// Absolute canonical path on disk.
    pub abs_path: PathBuf,
    pub sha256: String,
}

/// Location where a top-level SystemVerilog design unit was discovered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitLocation {
    pub kind: SvUnitKind,
    pub name: String,
    pub core: String,
    pub file: String,
    pub line: usize,
    pub parameters: Vec<String>,
}

/// Two cores (or files) defining the same top-level SystemVerilog unit name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceCollision {
    pub kind: SvUnitKind,
    pub name: String,
    pub first_core: String,
    pub first_file: String,
    pub first_line: usize,
    pub second_core: String,
    pub second_file: String,
    pub second_line: usize,
}

/// One resolved core node in topological order (leaves first, root last).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCore {
    pub name: String,
    pub version: String,
    pub standard: String,
    pub top: Option<String>,
    pub source_desc: String,
    pub manifest_dir: PathBuf,
    pub manifest_sha256: String,
    pub active_features: Vec<String>,
    pub dependencies: Vec<String>,
    pub include_dirs: Vec<PathBuf>,
    pub defines: BTreeMap<String, String>,
    pub files: Vec<ResolvedFile>,
}

/// Options controlling [`resolve_manifest`].
#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    pub features: Vec<String>,
    pub include_sim: bool,
    pub include_formal: bool,
}

/// Fully resolved IP core DAG ready for verification, locking, or emission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedGraph {
    pub root_core: String,
    pub root_dir: PathBuf,
    pub top_module: Option<String>,
    /// Cores in topological compilation order (dependencies before dependents).
    pub cores: Vec<ResolvedCore>,
    /// Ordered HDL source files ready for compilation (`packages` -> `interfaces` -> `rtl`, plus optional `sim_only`/`formal`).
    pub ordered_sources: Vec<ResolvedFile>,
    /// Ordered constraint files.
    pub constraints: Vec<ResolvedFile>,
    /// Deduplicated include directories in topological order.
    pub include_dirs: Vec<String>,
    /// Merged preprocessor defines (root overrides leaf on same key).
    pub defines: BTreeMap<String, String>,
    /// All top-level SV design units found across resolved sources.
    pub units: Vec<UnitLocation>,
    /// Any colliding top-level SV design units across the graph.
    pub collisions: Vec<NamespaceCollision>,
    /// Warnings (e.g. imported package not found earlier in compilation order).
    pub warnings: Vec<String>,
}

/// Compact summary returned by `ahi ip check` and `ahi-tools-ip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub root_core: String,
    pub core_count: usize,
    pub source_file_count: usize,
    pub unit_count: usize,
    pub ok: bool,
    pub collisions: Vec<NamespaceCollision>,
    pub warnings: Vec<String>,
}

impl ResolvedGraph {
    /// Summarize validation status into a [`CheckReport`].
    pub fn check_report(&self) -> CheckReport {
        CheckReport {
            root_core: self.root_core.clone(),
            core_count: self.cores.len(),
            source_file_count: self.ordered_sources.len(),
            unit_count: self.units.len(),
            ok: self.collisions.is_empty(),
            collisions: self.collisions.clone(),
            warnings: self.warnings.clone(),
        }
    }
}

struct LoadedNode {
    manifest: IpManifest,
    dir: PathBuf,
    manifest_sha256: String,
    source_desc: String,
    active_features: BTreeSet<String>,
    dep_dirs: BTreeMap<String, (PathBuf, String, Vec<String>)>,
}

fn display_rel(root_dir: &Path, abs: &Path) -> String {
    match abs.strip_prefix(root_dir) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => abs.to_string_lossy().replace('\\', "/"),
    }
}

/// Resolve an `ahi.ip.toml` manifest and all active `path` dependencies into a
/// cycle-free topological compilation graph, running the SystemVerilog global
/// namespace collision guard across every resolved source file.
pub fn resolve_manifest(
    manifest_path: &Path,
    opts: &ResolveOptions,
) -> Result<ResolvedGraph, IpError> {
    let manifest_file = if manifest_path.is_dir() {
        manifest_path.join(MANIFEST_NAME)
    } else {
        manifest_path.to_path_buf()
    };
    let canonical_manifest = fs::canonicalize(&manifest_file).map_err(|e| {
        IpError::new(format!(
            "cannot locate manifest `{}`: {e}",
            manifest_file.display()
        ))
    })?;
    let root_dir = canonical_manifest
        .parent()
        .ok_or_else(|| IpError::new("manifest path has no parent directory"))?
        .to_path_buf();

    let mut nodes: BTreeMap<String, LoadedNode> = BTreeMap::new();
    let mut name_to_dir: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut visiting: Vec<String> = Vec::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut topo_order: Vec<String> = Vec::new();

    let root_features: BTreeSet<String> = opts.features.iter().cloned().collect();
    let root_name = load_recursive(
        &canonical_manifest,
        "root".to_owned(),
        &root_features,
        &mut nodes,
        &mut name_to_dir,
        &mut visiting,
        &mut visited,
        &mut topo_order,
    )?;

    let mut resolved_cores = Vec::with_capacity(topo_order.len());
    let mut packages = Vec::new();
    let mut interfaces = Vec::new();
    let mut rtl = Vec::new();
    let mut sim_only = Vec::new();
    let mut formal = Vec::new();
    let mut constraints = Vec::new();
    let mut include_dirs_seen: BTreeSet<String> = BTreeSet::new();
    let mut include_dirs: Vec<String> = Vec::new();
    let mut defines: BTreeMap<String, String> = BTreeMap::new();

    for core_name in &topo_order {
        let node = nodes.get(core_name).ok_or_else(|| {
            IpError::new(format!("internal resolver error: missing `{core_name}`"))
        })?;
        let mut core_files = Vec::new();
        let mut core_inc_dirs = Vec::new();
        let mut core_defines = node.manifest.sources.defines.clone();

        // Collect base + active-feature sources.
        let mut pkg_paths = node.manifest.sources.packages.clone();
        let mut if_paths = node.manifest.sources.interfaces.clone();
        let mut rtl_paths = node.manifest.sources.rtl.clone();
        let mut inc_paths = node.manifest.sources.include_dirs.clone();
        for fname in &node.active_features {
            if let Some(fspec) = node.manifest.features.get(fname) {
                pkg_paths.extend(fspec.packages.iter().cloned());
                if_paths.extend(fspec.interfaces.iter().cloned());
                rtl_paths.extend(fspec.rtl.iter().cloned());
                inc_paths.extend(fspec.include_dirs.iter().cloned());
                for (k, v) in &fspec.defines {
                    core_defines.insert(k.clone(), v.clone());
                }
            }
        }

        for inc in inc_paths {
            let abs = node.dir.join(&inc);
            let canon = fs::canonicalize(&abs).unwrap_or(abs);
            let disp = display_rel(&root_dir, &canon);
            if include_dirs_seen.insert(disp.clone()) {
                include_dirs.push(disp);
            }
            core_inc_dirs.push(canon);
        }
        for (k, v) in &core_defines {
            defines.insert(k.clone(), v.clone());
        }

        let mut add_files = |paths: &[String],
                             role: SourceRole,
                             bucket: &mut Vec<ResolvedFile>|
         -> Result<(), IpError> {
            for rel in paths {
                let abs = node.dir.join(rel);
                if !abs.is_file() {
                    return Err(IpError::new(format!(
                        "core `{}` references missing file `{rel}` (resolved: `{}`)",
                        node.manifest.package.name,
                        abs.display()
                    )));
                }
                let canon = fs::canonicalize(&abs).map_err(|e| {
                    IpError::new(format!("cannot canonicalize `{}`: {e}", abs.display()))
                })?;
                let sha256 = compute_file_sha256(&canon)?;
                let rf = ResolvedFile {
                    core: node.manifest.package.name.clone(),
                    role,
                    core_rel_path: rel.replace('\\', "/"),
                    display_path: display_rel(&root_dir, &canon),
                    abs_path: canon,
                    sha256,
                };
                core_files.push(rf.clone());
                bucket.push(rf);
            }
            Ok(())
        };

        add_files(&pkg_paths, SourceRole::Package, &mut packages)?;
        add_files(&if_paths, SourceRole::Interface, &mut interfaces)?;
        add_files(&rtl_paths, SourceRole::Rtl, &mut rtl)?;
        if opts.include_sim {
            add_files(
                &node.manifest.sources.sim_only,
                SourceRole::SimOnly,
                &mut sim_only,
            )?;
        }
        if opts.include_formal {
            add_files(
                &node.manifest.sources.formal,
                SourceRole::Formal,
                &mut formal,
            )?;
        }
        add_files(
            &node.manifest.constraints.vivado,
            SourceRole::ConstraintVivado,
            &mut constraints,
        )?;
        add_files(
            &node.manifest.constraints.quartus,
            SourceRole::ConstraintQuartus,
            &mut constraints,
        )?;
        add_files(
            &node.manifest.constraints.yosys,
            SourceRole::ConstraintYosys,
            &mut constraints,
        )?;
        add_files(
            &node.manifest.constraints.sdc,
            SourceRole::ConstraintSdc,
            &mut constraints,
        )?;

        resolved_cores.push(ResolvedCore {
            name: node.manifest.package.name.clone(),
            version: node.manifest.package.version.clone(),
            standard: node.manifest.package.standard.as_str().to_owned(),
            top: node.manifest.package.top.clone(),
            source_desc: node.source_desc.clone(),
            manifest_dir: node.dir.clone(),
            manifest_sha256: node.manifest_sha256.clone(),
            active_features: node.active_features.iter().cloned().collect(),
            dependencies: node.dep_dirs.keys().cloned().collect(),
            include_dirs: core_inc_dirs,
            defines: core_defines,
            files: core_files,
        });
    }

    // Compilation order: packages -> interfaces -> rtl -> optional sim/formal.
    let mut ordered_sources = Vec::new();
    ordered_sources.extend(packages);
    ordered_sources.extend(interfaces);
    ordered_sources.extend(rtl);
    ordered_sources.extend(sim_only);
    ordered_sources.extend(formal);

    // Run SystemVerilog global-namespace guard & package import-order check.
    let mut units: Vec<UnitLocation> = Vec::new();
    let mut collisions: Vec<NamespaceCollision> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut seen_units: BTreeMap<(SvUnitKind, String), UnitLocation> = BTreeMap::new();
    let mut defined_packages: BTreeSet<String> = BTreeSet::new();

    for file in &ordered_sources {
        let Ok(src) = fs::read_to_string(&file.abs_path) else {
            warnings.push(format!(
                "cannot read UTF-8 source `{}` for SV scan",
                file.display_path
            ));
            continue;
        };
        let scanned = scan_sv_source(&src);
        for pkg in &scanned.imports {
            if !defined_packages.contains(pkg) && pkg != "std" {
                warnings.push(format!(
                    "`{}` (core `{}`) imports package `{pkg}` which was not compiled earlier in the dependency graph",
                    file.display_path, file.core
                ));
            }
        }
        for unit in scanned.units {
            let loc = UnitLocation {
                kind: unit.kind,
                name: unit.name.clone(),
                core: file.core.clone(),
                file: file.display_path.clone(),
                line: unit.line,
                parameters: unit.parameters,
            };
            if unit.kind == SvUnitKind::Package {
                defined_packages.insert(unit.name.clone());
            }
            let key = (unit.kind, unit.name);
            if let Some(prev) = seen_units.get(&key) {
                collisions.push(NamespaceCollision {
                    kind: key.0,
                    name: key.1,
                    first_core: prev.core.clone(),
                    first_file: prev.file.clone(),
                    first_line: prev.line,
                    second_core: loc.core.clone(),
                    second_file: loc.file.clone(),
                    second_line: loc.line,
                });
            } else {
                seen_units.insert(key, loc.clone());
            }
            units.push(loc);
        }
    }

    let top_module = resolved_cores.last().and_then(|c| c.top.clone());

    Ok(ResolvedGraph {
        root_core: root_name,
        root_dir,
        top_module,
        cores: resolved_cores,
        ordered_sources,
        constraints,
        include_dirs,
        defines,
        units,
        collisions,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn load_recursive(
    manifest_file: &Path,
    source_desc: String,
    requested_features: &BTreeSet<String>,
    nodes: &mut BTreeMap<String, LoadedNode>,
    name_to_dir: &mut BTreeMap<String, PathBuf>,
    visiting: &mut Vec<String>,
    visited: &mut BTreeSet<String>,
    topo_order: &mut Vec<String>,
) -> Result<String, IpError> {
    let manifest = IpManifest::load(manifest_file)?;
    let dir = manifest_file
        .parent()
        .ok_or_else(|| IpError::new("manifest has no parent directory"))?
        .to_path_buf();
    let name = manifest.package.name.clone();

    // Enforce single path/origin per core name.
    if let Some(existing_dir) = name_to_dir.get(&name) {
        if existing_dir != &dir {
            return Err(IpError::new(format!(
                "core `{name}` resolved to two different locations: `{}` and `{}`",
                existing_dir.display(),
                dir.display()
            )));
        }
    } else {
        name_to_dir.insert(name.clone(), dir.clone());
    }

    // Cycle detection.
    if let Some(pos) = visiting.iter().position(|n| n == &name) {
        let mut cycle: Vec<&str> = visiting[pos..].iter().map(String::as_str).collect();
        cycle.push(&name);
        return Err(IpError::new(format!(
            "dependency cycle detected: {}",
            cycle.join(" -> ")
        )));
    }

    // Activate default + requested features and verify they exist.
    let mut active_features = BTreeSet::new();
    if manifest.features.contains_key("default") {
        active_features.insert("default".to_owned());
    }
    for f in requested_features {
        if !manifest.features.contains_key(f) {
            return Err(IpError::new(format!(
                "core `{name}` does not define feature `{f}`"
            )));
        }
        active_features.insert(f.clone());
    }

    // If already visited, merge any newly requested features and skip re-traversal.
    if visited.contains(&name) {
        if let Some(existing) = nodes.get_mut(&name) {
            existing.active_features.extend(active_features);
        }
        return Ok(name);
    }

    let manifest_sha256 = compute_file_sha256(manifest_file)?;

    // Determine which optional dependencies are activated by features.
    let mut enabled_optional_deps: BTreeSet<String> = BTreeSet::new();
    for f in &active_features {
        if let Some(fspec) = manifest.features.get(f) {
            enabled_optional_deps.extend(fspec.deps.iter().cloned());
        }
    }

    visiting.push(name.clone());
    let mut dep_dirs: BTreeMap<String, (PathBuf, String, Vec<String>)> = BTreeMap::new();

    for (dep_key, dep) in &manifest.dependencies {
        if dep.optional && !enabled_optional_deps.contains(dep_key) {
            continue;
        }
        let dep_path = if let Some(rel) = &dep.path {
            let candidate = dir.join(rel);
            let dep_manifest = if candidate.is_dir() {
                candidate.join(MANIFEST_NAME)
            } else {
                candidate
            };
            fs::canonicalize(&dep_manifest).map_err(|e| {
                IpError::new(format!(
                    "core `{name}` dependency `{dep_key}` path `{rel}` not found: {e}"
                ))
            })?
        } else if let Some(git) = &dep.git {
            return Err(IpError::new(format!(
                "core `{name}` dependency `{dep_key}` (`git = {git}`) requires a local vendor/cache checkout; offline resolution only reads local paths"
            )));
        } else if let Some(url) = &dep.url {
            return Err(IpError::new(format!(
                "core `{name}` dependency `{dep_key}` (`url = {url}`) requires a local vendor/cache checkout; offline resolution only reads local paths"
            )));
        } else {
            return Err(IpError::new(format!(
                "dependency `{dep_key}` has no source"
            )));
        };

        let dep_feats: BTreeSet<String> = dep.features.iter().cloned().collect();
        let dep_src_desc = dep
            .path
            .as_ref()
            .map(|p| format!("path:{p}"))
            .unwrap_or_else(|| "local".to_owned());
        let child_name = load_recursive(
            &dep_path,
            dep_src_desc.clone(),
            &dep_feats,
            nodes,
            name_to_dir,
            visiting,
            visited,
            topo_order,
        )?;
        dep_dirs.insert(child_name, (dep_path, dep_src_desc, dep.features.clone()));
    }

    visiting.pop();
    visited.insert(name.clone());
    topo_order.push(name.clone());
    nodes.insert(
        name.clone(),
        LoadedNode {
            manifest,
            dir,
            manifest_sha256,
            source_desc,
            active_features,
            dep_dirs,
        },
    );
    Ok(name)
}
