//! ahi library: the pre-commit-compatible runner (`precommit`), the model picker and
//! chat terminal screens (`tui`, `chat`), the provider harness (`harness`), and
//! the development container command (`dev`).
//!
//! The package, the library target, and the binary are all named `ahi`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub(crate) mod agent;
pub(crate) mod chat;
pub mod cli;
mod clipboard;
pub(crate) mod dev;
pub mod directories;
pub(crate) mod error;
pub(crate) mod exec;
pub(crate) mod execution;
pub mod harness;
pub(crate) mod osc7501;
pub mod precommit;
pub mod runtime;
pub(crate) mod sandbox;
pub(crate) mod serve;
pub(crate) mod service;
pub(crate) mod session;
pub(crate) mod skills;
mod system_prompt;
pub(crate) mod term;
pub(crate) mod terminal_host;
mod tool_policy;
pub(crate) mod tools;
pub(crate) mod tui;
pub(crate) mod update;
mod util;
mod yaml_safe;

#[cfg(test)]
#[path = "../tests/support/fixture_directory.rs"]
mod fixture_directory;

pub use error::{Error, Result};
pub use execution::environment::{base_env_names, default_toolchain_names};

/// Version baked in from the library package. The `ahi` binary uses the same number.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Schema level of upstream pre-commit this crate claims to parse.
pub const PRE_COMMIT_SCHEMA: &str = "4.7.0";
