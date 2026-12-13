#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
//! Deterministic, offline-first Verilog and SystemVerilog IP core manager.
//!
//! Manages `ahi.ip.toml` manifests, `ahi.ip.lock` SHA-256 lockfiles, topological
//! compilation-order resolution, SystemVerilog global-namespace collision checks,
//! and multi-tool filelist / TCL / `compile_ip.json` generation.

pub mod emit;
pub mod lockfile;
pub mod manifest;
pub mod resolve;

use std::fmt;

/// Error returned by `ahi-ip` manifest, resolution, lockfile, or emission operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpError(String);

impl IpError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for IpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IpError {}

pub use emit::{emit_target, EmitOptions, EmitTarget, EmittedOutput};
pub use lockfile::{
    compute_file_sha256, compute_file_sha256_bounded, generate_lockfile, verify_lockfile,
    IpLockfile, LockDrift, LockVerifyReport, LockedCore, DEFAULT_MAX_FILE_BYTES, LOCKFILE_NAME,
};
pub use manifest::{
    starter_manifest, ConstraintsSection, DepSpec, FeatureSpec, HdlStandard, IpManifest,
    PackageSection, ParamSpec, SourcesSection, WorkspaceSection, MANIFEST_NAME,
};
pub use resolve::{
    resolve_manifest, CheckReport, NamespaceCollision, ResolveOptions, ResolvedCore, ResolvedFile,
    ResolvedGraph, SourceRole, UnitLocation,
};
