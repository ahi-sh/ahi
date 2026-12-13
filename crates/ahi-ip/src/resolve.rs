//! Topological DAG resolution, feature propagation, SystemVerilog global-namespace
//! collision guard, and package import-order verification.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ahi_tools_hdl::sv::{scan_sv_source, SvUnitKind};
use serde::{Deserialize, Serialize};

use crate::lockfile::{
    compute_file_sha256_bounded, read_bounded_bytes, sha256_hex_bytes, DEFAULT_MAX_FILE_BYTES,
};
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
    /// Optional canonical containment root. When set, the root manifest, all
    /// resolved `path` dependency manifests, source/constraint files, and
    /// include directories must canonicalize inside this directory.
    pub boundary_root: Option<PathBuf>,
    /// Maximum byte size permitted for any single manifest or source file
    /// (defaults to [`DEFAULT_MAX_FILE_BYTES`] when `None`).
    pub max_file_bytes: Option<u64>,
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

fn ensure_within(path: &Path, boundary: &Path, label: &str) -> Result<(), IpError> {
    if path.starts_with(boundary) {
        Ok(())
    } else {
        Err(IpError::new(format!(
            "{label} `{}` escapes allowed root `{}`",
            path.display(),
            boundary.display()
        )))
    }
}

/// Resolve an `ahi.ip.toml` manifest and all active `path` dependencies into a
/// cycle-free topological compilation graph, running the SystemVerilog global
/// namespace collision guard across every resolved source file.
pub fn resolve_manifest(
    manifest_path: &Path,
    opts: &ResolveOptions,
) -> Result<ResolvedGraph, IpError> {
    let max_bytes = opts.max_file_bytes.unwrap_or(DEFAULT_MAX_FILE_BYTES);
    let boundary_root = match &opts.boundary_root {
        Some(root) => Some(fs::canonicalize(root).map_err(|e| {
            IpError::new(format!(
                "cannot canonicalize boundary root `{}`: {e}",
                root.display()
            ))
        })?),
        None => None,
    };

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
    if let Some(boundary) = boundary_root.as_deref() {
        ensure_within(&canonical_manifest, boundary, "manifest")?;
    }
    let root_dir = canonical_manifest
        .parent()
        .ok_or_else(|| IpError::new("manifest path has no parent directory"))?
        .to_path_buf();

    let mut nodes: BTreeMap<String, LoadedNode> = BTreeMap::new();
    let mut name_to_dir: BTreeMap<String, PathBuf> = BTreeMap::new();

    let root_features: BTreeSet<String> = opts.features.iter().cloned().collect();
    let root_name = discover_node(
        &canonical_manifest,
        "root".to_owned(),
        &root_features,
        boundary_root.as_deref(),
        max_bytes,
        &mut nodes,
        &mut name_to_dir,
    )?;

    // Phase 2: deterministic 3-color DFS cycle check and topological sort over
    // the converged dependency graph (ensures diamond-activated optional deps
    // always precede their dependents).
    let mut topo_order: Vec<String> = Vec::with_capacity(nodes.len());
    let mut visiting: Vec<String> = Vec::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    topo_sort(
        &root_name,
        &nodes,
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
    // Single-read cache for HDL source text so we hash and SV-scan each file once.
    let mut source_texts: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();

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
            ensure_within(&canon, &node.dir, "include directory")?;
            if let Some(boundary) = boundary_root.as_deref() {
                ensure_within(&canon, boundary, "include directory")?;
            }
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
                             retain_utf8: bool,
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
                ensure_within(&canon, &node.dir, "source file")?;
                if let Some(boundary) = boundary_root.as_deref() {
                    ensure_within(&canon, boundary, "source file")?;
                }
                let sha256 = if retain_utf8 {
                    let bytes = read_bounded_bytes(&canon, max_bytes, "source file")?;
                    let hash = sha256_hex_bytes(&bytes);
                    source_texts
                        .entry(canon.clone())
                        .or_insert_with(|| String::from_utf8(bytes).ok());
                    hash
                } else {
                    compute_file_sha256_bounded(&canon, max_bytes)?
                };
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

        add_files(&pkg_paths, SourceRole::Package, true, &mut packages)?;
        add_files(&if_paths, SourceRole::Interface, true, &mut interfaces)?;
        add_files(&rtl_paths, SourceRole::Rtl, true, &mut rtl)?;
        if opts.include_sim {
            add_files(
                &node.manifest.sources.sim_only,
                SourceRole::SimOnly,
                true,
                &mut sim_only,
            )?;
        }
        if opts.include_formal {
            add_files(
                &node.manifest.sources.formal,
                SourceRole::Formal,
                true,
                &mut formal,
            )?;
        }
        add_files(
            &node.manifest.constraints.vivado,
            SourceRole::ConstraintVivado,
            false,
            &mut constraints,
        )?;
        add_files(
            &node.manifest.constraints.quartus,
            SourceRole::ConstraintQuartus,
            false,
            &mut constraints,
        )?;
        add_files(
            &node.manifest.constraints.yosys,
            SourceRole::ConstraintYosys,
            false,
            &mut constraints,
        )?;
        add_files(
            &node.manifest.constraints.sdc,
            SourceRole::ConstraintSdc,
            false,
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
        let Some(Some(src)) = source_texts.get(&file.abs_path) else {
            warnings.push(format!(
                "cannot read UTF-8 source `{}` for SV scan",
                file.display_path
            ));
            continue;
        };
        let scanned = scan_sv_source(src);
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

fn resolve_dep_manifest(
    core_name: &str,
    core_dir: &Path,
    dep_key: &str,
    dep: &crate::manifest::DepSpec,
    boundary_root: Option<&Path>,
) -> Result<(PathBuf, String), IpError> {
    if let Some(rel) = &dep.path {
        let candidate = core_dir.join(rel);
        let dep_manifest = if candidate.is_dir() {
            candidate.join(MANIFEST_NAME)
        } else {
            candidate
        };
        let canon = fs::canonicalize(&dep_manifest).map_err(|e| {
            IpError::new(format!(
                "core `{core_name}` dependency `{dep_key}` path `{rel}` not found: {e}"
            ))
        })?;
        if let Some(boundary) = boundary_root {
            ensure_within(
                &canon,
                boundary,
                &format!("dependency `{dep_key}` manifest"),
            )?;
        }
        Ok((canon, format!("path:{rel}")))
    } else if let Some(git) = &dep.git {
        Err(IpError::new(format!(
            "core `{core_name}` dependency `{dep_key}` (`git = {git}`) requires a local vendor/cache checkout; offline resolution only reads local paths"
        )))
    } else if let Some(url) = &dep.url {
        Err(IpError::new(format!(
            "core `{core_name}` dependency `{dep_key}` (`url = {url}`) requires a local vendor/cache checkout; offline resolution only reads local paths"
        )))
    } else {
        Err(IpError::new(format!(
            "dependency `{dep_key}` has no source"
        )))
    }
}

/// Phase 1: Discover all reachable cores and propagate features to fixed point.
/// Re-visiting a core with newly requested features activates any newly enabled
/// optional dependencies and propagates their features as well.
fn discover_node(
    manifest_file: &Path,
    source_desc: String,
    requested_features: &BTreeSet<String>,
    boundary_root: Option<&Path>,
    max_bytes: u64,
    nodes: &mut BTreeMap<String, LoadedNode>,
    name_to_dir: &mut BTreeMap<String, PathBuf>,
) -> Result<String, IpError> {
    let manifest = IpManifest::load_bounded(manifest_file, max_bytes)?;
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

    // Validate requested features exist on this core.
    let mut incoming_features = BTreeSet::new();
    if manifest.features.contains_key("default") {
        incoming_features.insert("default".to_owned());
    }
    for f in requested_features {
        if !manifest.features.contains_key(f) {
            return Err(IpError::new(format!(
                "core `{name}` does not define feature `{f}`"
            )));
        }
        incoming_features.insert(f.clone());
    }

    // Insert or merge features; skip re-expansion when no new features arrived
    // on an already-discovered node (guarantees termination even on cycles).
    let already_loaded = nodes.contains_key(&name);
    if !already_loaded {
        let manifest_sha256 = compute_file_sha256_bounded(manifest_file, max_bytes)?;
        nodes.insert(
            name.clone(),
            LoadedNode {
                manifest: manifest.clone(),
                dir: dir.clone(),
                manifest_sha256,
                source_desc,
                active_features: incoming_features.clone(),
                dep_dirs: BTreeMap::new(),
            },
        );
    } else if let Some(existing) = nodes.get_mut(&name) {
        let prev_len = existing.active_features.len();
        existing.active_features.extend(incoming_features);
        if existing.active_features.len() == prev_len {
            return Ok(name);
        }
    }

    // Determine all currently active dependencies for this node (including any
    // optional dependencies activated by newly merged features).
    let active_features = nodes
        .get(&name)
        .map(|n| n.active_features.clone())
        .unwrap_or_default();
    let mut enabled_optional_deps: BTreeSet<String> = BTreeSet::new();
    for f in &active_features {
        if let Some(fspec) = manifest.features.get(f) {
            enabled_optional_deps.extend(fspec.deps.iter().cloned());
        }
    }

    let mut resolved_edges = Vec::new();
    for (dep_key, dep) in &manifest.dependencies {
        if dep.optional && !enabled_optional_deps.contains(dep_key) {
            continue;
        }
        let (dep_path, dep_src_desc) =
            resolve_dep_manifest(&name, &dir, dep_key, dep, boundary_root)?;
        let dep_feats: BTreeSet<String> = dep.features.iter().cloned().collect();
        let child_name = discover_node(
            &dep_path,
            dep_src_desc.clone(),
            &dep_feats,
            boundary_root,
            max_bytes,
            nodes,
            name_to_dir,
        )?;
        resolved_edges.push((child_name, dep_path, dep_src_desc, dep.features.clone()));
    }

    if let Some(node) = nodes.get_mut(&name) {
        for (child_name, dep_path, dep_src_desc, dep_features) in resolved_edges {
            node.dep_dirs
                .insert(child_name, (dep_path, dep_src_desc, dep_features));
        }
    }

    Ok(name)
}

/// Phase 2: 3-color DFS detecting cycles and emitting topological order
/// (dependencies strictly before dependents).
fn topo_sort(
    name: &str,
    nodes: &BTreeMap<String, LoadedNode>,
    visiting: &mut Vec<String>,
    visited: &mut BTreeSet<String>,
    topo_order: &mut Vec<String>,
) -> Result<(), IpError> {
    if visited.contains(name) {
        return Ok(());
    }
    if let Some(pos) = visiting.iter().position(|n| n == name) {
        let mut cycle: Vec<&str> = visiting[pos..].iter().map(String::as_str).collect();
        cycle.push(name);
        return Err(IpError::new(format!(
            "dependency cycle detected: {}",
            cycle.join(" -> ")
        )));
    }
    visiting.push(name.to_owned());
    if let Some(node) = nodes.get(name) {
        for child_name in node.dep_dirs.keys() {
            topo_sort(child_name, nodes, visiting, visited, topo_order)?;
        }
    }
    visiting.pop();
    visited.insert(name.to_owned());
    topo_order.push(name.to_owned());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn diamond_dependency_propagates_features_and_orders_optional_deps_first() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        for sub in ["top", "a", "b", "c", "d"] {
            fs::create_dir_all(root.join(sub).join("rtl")).unwrap();
            fs::write(
                root.join(sub).join("rtl").join(format!("{sub}.sv")),
                format!("module {sub}; endmodule\n"),
            )
            .unwrap();
        }
        fs::write(
            root.join("d/ahi.ip.toml"),
            "[package]\nname = \"d\"\nversion = \"0.1.0\"\n[sources]\nrtl = [\"rtl/d.sv\"]\n",
        )
        .unwrap();
        fs::write(
            root.join("c/ahi.ip.toml"),
            r#"[package]
name = "c"
version = "0.1.0"
[sources]
rtl = ["rtl/c.sv"]
[dependencies]
d = { path = "../d", optional = true }
[features]
extra = { deps = ["d"] }
"#,
        )
        .unwrap();
        // `a` visits `c` first with NO features; `b` visits `c` second WITH `extra`.
        fs::write(
            root.join("a/ahi.ip.toml"),
            r#"[package]
name = "a"
version = "0.1.0"
[sources]
rtl = ["rtl/a.sv"]
[dependencies]
c = { path = "../c" }
"#,
        )
        .unwrap();
        fs::write(
            root.join("b/ahi.ip.toml"),
            r#"[package]
name = "b"
version = "0.1.0"
[sources]
rtl = ["rtl/b.sv"]
[dependencies]
c = { path = "../c", features = ["extra"] }
"#,
        )
        .unwrap();
        fs::write(
            root.join("top/ahi.ip.toml"),
            r#"[package]
name = "top"
version = "0.1.0"
top = "top"
[sources]
rtl = ["rtl/top.sv"]
[dependencies]
a = { path = "../a" }
b = { path = "../b" }
"#,
        )
        .unwrap();

        let graph = resolve_manifest(
            &root.join("top/ahi.ip.toml"),
            &ResolveOptions {
                boundary_root: Some(root.to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        let names: Vec<&str> = graph.cores.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"d"), "diamond optional dep `d` must load");
        let pos = |n: &str| names.iter().position(|&x| x == n).unwrap();
        assert!(
            pos("d") < pos("c"),
            "`d` must compile before `c`: {names:?}"
        );
        assert!(
            pos("c") < pos("a"),
            "`c` must compile before `a`: {names:?}"
        );
        assert!(
            pos("c") < pos("b"),
            "`c` must compile before `b`: {names:?}"
        );
    }

    #[test]
    fn boundary_root_blocks_escaping_dep_paths() {
        let outer = tempdir().unwrap();
        let workspace = outer.path().join("ws");
        let outside = outer.path().join("secret");
        fs::create_dir_all(workspace.join("rtl")).unwrap();
        fs::create_dir_all(outside.join("rtl")).unwrap();
        fs::write(outside.join("rtl/s.sv"), "module s; endmodule\n").unwrap();
        fs::write(
            outside.join("ahi.ip.toml"),
            "[package]\nname = \"secret\"\nversion = \"0.1.0\"\n[sources]\nrtl = [\"rtl/s.sv\"]\n",
        )
        .unwrap();
        fs::write(workspace.join("rtl/t.sv"), "module t; endmodule\n").unwrap();
        fs::write(
            workspace.join("ahi.ip.toml"),
            "[package]\nname = \"top\"\nversion = \"0.1.0\"\n[sources]\nrtl = [\"rtl/t.sv\"]\n[dependencies]\nsecret = { path = \"../secret\" }\n",
        )
        .unwrap();

        let err = resolve_manifest(
            &workspace.join("ahi.ip.toml"),
            &ResolveOptions {
                boundary_root: Some(workspace.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("escapes allowed root"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn in_core_symlink_escape_is_rejected() {
        use std::os::unix::fs::symlink;
        let outer = tempdir().unwrap();
        let core = outer.path().join("core");
        fs::create_dir_all(core.join("rtl")).unwrap();
        let outside = outer.path().join("outside.sv");
        fs::write(&outside, "module leak; endmodule\n").unwrap();
        symlink(&outside, core.join("rtl/leak.sv")).unwrap();
        fs::write(
            core.join("ahi.ip.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n[sources]\nrtl = [\"rtl/leak.sv\"]\n",
        )
        .unwrap();

        let err =
            resolve_manifest(&core.join("ahi.ip.toml"), &ResolveOptions::default()).unwrap_err();
        assert!(err.to_string().contains("escapes allowed root"), "{err}");
    }
}
