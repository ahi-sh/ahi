//! Typed `ahi.ip.toml` manifest schema, validation, and starter template.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::IpError;

/// Default manifest filename for an IP core or workspace.
pub const MANIFEST_NAME: &str = "ahi.ip.toml";

/// Supported Verilog / SystemVerilog language standard levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HdlStandard {
    V2001,
    V2005,
    Sv2009,
    Sv2012,
    #[default]
    Sv2017,
}

impl HdlStandard {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V2001 => "v2001",
            Self::V2005 => "v2005",
            Self::Sv2009 => "sv2009",
            Self::Sv2012 => "sv2012",
            Self::Sv2017 => "sv2017",
        }
    }
}

/// Core metadata under `[package]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSection {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub standard: HdlStandard,
    #[serde(default)]
    pub top: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Monorepo workspace definition under `[workspace]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSection {
    #[serde(default)]
    pub members: Vec<String>,
}

/// Explicit source groups under `[sources]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcesSection {
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub interfaces: Vec<String>,
    #[serde(default)]
    pub rtl: Vec<String>,
    #[serde(default)]
    pub include_dirs: Vec<String>,
    #[serde(default)]
    pub defines: BTreeMap<String, String>,
    #[serde(default)]
    pub sim_only: Vec<String>,
    #[serde(default)]
    pub formal: Vec<String>,
}

/// Per-vendor timing/physical constraints under `[constraints]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConstraintsSection {
    #[serde(default)]
    pub vivado: Vec<String>,
    #[serde(default)]
    pub quartus: Vec<String>,
    #[serde(default)]
    pub yosys: Vec<String>,
    #[serde(default)]
    pub sdc: Vec<String>,
}

/// Parameter specification under `[parameters.<NAME>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamSpec {
    pub default: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub min: Option<i64>,
    #[serde(default)]
    pub max: Option<i64>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Optional feature definition under `[features.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureSpec {
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub interfaces: Vec<String>,
    #[serde(default)]
    pub rtl: Vec<String>,
    #[serde(default)]
    pub include_dirs: Vec<String>,
    #[serde(default)]
    pub defines: BTreeMap<String, String>,
    #[serde(default)]
    pub deps: Vec<String>,
}

/// Dependency specification under `[dependencies.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepSpec {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub git: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub optional: bool,
}

/// Complete parsed `ahi.ip.toml` manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IpManifest {
    pub package: PackageSection,
    #[serde(default)]
    pub workspace: Option<WorkspaceSection>,
    #[serde(default)]
    pub sources: SourcesSection,
    #[serde(default)]
    pub constraints: ConstraintsSection,
    #[serde(default)]
    pub parameters: BTreeMap<String, ParamSpec>,
    #[serde(default)]
    pub features: BTreeMap<String, FeatureSpec>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DepSpec>,
}

impl IpManifest {
    /// Parse and validate an `ahi.ip.toml` string.
    pub fn parse_str(text: &str) -> Result<Self, IpError> {
        let manifest: Self = toml::from_str(text)
            .map_err(|e| IpError::new(format!("invalid {MANIFEST_NAME}: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Load, parse, and validate an `ahi.ip.toml` file from disk, enforcing `max_bytes`.
    pub fn load_bounded(path: &Path, max_bytes: u64) -> Result<Self, IpError> {
        let text = crate::lockfile::read_bounded_string(path, max_bytes, "manifest")?;
        Self::parse_str(&text)
    }

    /// Load, parse, and validate an `ahi.ip.toml` file from disk (bounded at `DEFAULT_MAX_FILE_BYTES`).
    pub fn load(path: &Path) -> Result<Self, IpError> {
        Self::load_bounded(path, crate::lockfile::DEFAULT_MAX_FILE_BYTES)
    }

    /// Validate naming, pinned dependency invariants, and relative source path hygiene.
    pub fn validate(&self) -> Result<(), IpError> {
        if !valid_core_name(&self.package.name) {
            return Err(IpError::new(format!(
                "invalid package name `{}` (use lowercase letters, digits, '-', '_', or ':' for VLNV)",
                self.package.name
            )));
        }
        if self.package.version.trim().is_empty() {
            return Err(IpError::new("package.version must not be empty"));
        }
        // Validate all in-core relative source/include/constraint paths stay inside the core root.
        for (group, paths) in [
            ("sources.packages", &self.sources.packages),
            ("sources.interfaces", &self.sources.interfaces),
            ("sources.rtl", &self.sources.rtl),
            ("sources.include_dirs", &self.sources.include_dirs),
            ("sources.sim_only", &self.sources.sim_only),
            ("sources.formal", &self.sources.formal),
            ("constraints.vivado", &self.constraints.vivado),
            ("constraints.quartus", &self.constraints.quartus),
            ("constraints.yosys", &self.constraints.yosys),
            ("constraints.sdc", &self.constraints.sdc),
        ] {
            for p in paths {
                validate_core_rel_path(group, p)?;
            }
        }
        for (fname, fspec) in &self.features {
            if !valid_feature_name(fname) {
                return Err(IpError::new(format!("invalid feature name `{fname}`")));
            }
            for p in fspec
                .packages
                .iter()
                .chain(&fspec.interfaces)
                .chain(&fspec.rtl)
                .chain(&fspec.include_dirs)
            {
                validate_core_rel_path(&format!("features.{fname}"), p)?;
            }
            for dep in &fspec.deps {
                if !self.dependencies.contains_key(dep) {
                    return Err(IpError::new(format!(
                        "feature `{fname}` references unknown dependency `{dep}`"
                    )));
                }
            }
        }
        for (dep_name, dep) in &self.dependencies {
            let sources_specified = usize::from(dep.path.is_some())
                + usize::from(dep.git.is_some())
                + usize::from(dep.url.is_some());
            if sources_specified != 1 {
                return Err(IpError::new(format!(
                    "dependency `{dep_name}` must specify exactly one of `path`, `git`, or `url`"
                )));
            }
            if let Some(path) = &dep.path {
                if path.trim().is_empty() || path.contains('\0') {
                    return Err(IpError::new(format!(
                        "dependency `{dep_name}` path must be non-empty and must not contain NUL bytes"
                    )));
                }
            }
            if dep.git.is_some()
                && dep
                    .rev
                    .as_deref()
                    .is_none_or(|r| r.trim().len() < 7 || !r.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(IpError::new(format!(
                    "git dependency `{dep_name}` must pin an immutable commit `rev` (at least 7 hex characters)"
                )));
            }
            if dep.url.is_some()
                && dep
                    .sha256
                    .as_deref()
                    .is_none_or(|h| h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(IpError::new(format!(
                    "url dependency `{dep_name}` must pin a 64-character hex `sha256` digest"
                )));
            }
        }
        Ok(())
    }
}

fn valid_core_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b':' | b'.')
        })
}

fn valid_feature_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn validate_core_rel_path(group: &str, raw: &str) -> Result<(), IpError> {
    if raw.trim().is_empty() {
        return Err(IpError::new(format!("{group} contains an empty path")));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(IpError::new(format!(
            "{group} path `{raw}` must be relative to the core manifest directory"
        )));
    }
    for comp in path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(IpError::new(format!(
                "{group} path `{raw}` must not escape the core directory with `..`"
            )));
        }
    }
    Ok(())
}

/// Generate a clean starter `ahi.ip.toml` template for `ahi ip init`.
pub fn starter_manifest(name: &str, top: Option<&str>) -> String {
    let top_line = match top {
        Some(t) => format!("top = \"{t}\"\n"),
        None => format!("top = \"{name}\"\n"),
    };
    format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
standard = "sv2017"
{top_line}license = "MIT"
description = "Verilog/SystemVerilog IP core managed by ahi-ip"

[sources]
packages = []
interfaces = []
rtl = []
include_dirs = ["rtl"]
sim_only = []
formal = []

[sources.defines]

[constraints]
vivado = []
quartus = []
yosys = []
sdc = []

[parameters]

[features]

[dependencies]
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_manifest_round_trips_and_validates() {
        let text = starter_manifest("fir_dsp", Some("fir_top"));
        let parsed = IpManifest::parse_str(&text).unwrap();
        assert_eq!(parsed.package.name, "fir_dsp");
        assert_eq!(parsed.package.top.as_deref(), Some("fir_top"));
    }

    #[test]
    fn rejects_parent_traversal_and_unpinned_git_deps() {
        let bad_path = r#"
[package]
name = "core_a"
version = "0.1.0"
[sources]
rtl = ["../escape.sv"]
"#;
        assert!(IpManifest::parse_str(bad_path).is_err());

        let bad_git = r#"
[package]
name = "core_a"
version = "0.1.0"
[dependencies]
sub = { git = "https://example.invalid/sub.git" }
"#;
        assert!(IpManifest::parse_str(bad_git).is_err());
    }
}
