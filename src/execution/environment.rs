//! Environment construction, secret-name filtering, and toolchain env validation.

use std::ffi::{OsStr, OsString};

use crate::error::{Error, Result};

/// Process basics a subprocess needs. This is not a toolchain location list.
pub const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "TERM",
];

/// Toolchain locations passed through by default when they are set.
///
/// `CARGO_HOME` and `RUSTUP_HOME` are where an already installed rustup/cargo
/// lives. Images often set them outside `$HOME`. `RUSTUP_TOOLCHAIN` selects
/// which installed toolchain to run. None of these install or update a toolchain.
pub const DEFAULT_TOOLCHAIN_ENV: &[&str] = &["CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"];

pub fn base_env_names() -> &'static [&'static str] {
    BASE_ENV
}

pub fn default_toolchain_names() -> &'static [&'static str] {
    DEFAULT_TOOLCHAIN_ENV
}

/// `None` when `name` is a valid toolchain location name. `Some` is the refusal.
pub fn toolchain_name_error(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("toolchain_env name cannot be empty".to_string());
    }
    if name.contains('=') || name.contains('\0') || name.contains('\n') {
        return Some(format!(
            "toolchain_env `{name}` is not a name. List names only, never values"
        ));
    }
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_');
    if !first_ok || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        return Some(format!(
            "toolchain_env `{name}` is not an environment variable name"
        ));
    }
    if is_secret_env_name(name) {
        return Some(format!(
            "toolchain_env `{name}` is a credential variable and is never passed through"
        ));
    }
    None
}

pub fn is_secret_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    starts_with_ignore_ascii_case(bytes, b"AWS_")
        || starts_with_ignore_ascii_case(bytes, b"AZURE_")
        || starts_with_ignore_ascii_case(bytes, b"GITHUB_")
        || contains_ignore_ascii_case(bytes, b"TOKEN")
        || contains_ignore_ascii_case(bytes, b"SECRET")
        || contains_ignore_ascii_case(bytes, b"PASSWORD")
        || contains_ignore_ascii_case(bytes, b"KEY")
}

fn starts_with_ignore_ascii_case(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

pub fn scrub_env<I, K, V>(vars: I, toolchain_env: &[String]) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut out = Vec::new();
    for (key, value) in vars {
        let key_os = key.as_ref();
        let Some(name) = key_os.to_str() else {
            continue;
        };
        if !kept_name(name, toolchain_env) {
            continue;
        }
        out.push((key_os.to_os_string(), value.as_ref().to_os_string()));
    }
    out.push((OsString::from("PRE_COMMIT"), OsString::from("1")));
    out
}

pub(crate) fn parse_toolchain_names(
    names: &[String],
    origin: &str,
    what: &str,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for name in names {
        if let Some(err) = toolchain_name_error(name) {
            return Err(Error::new(format!("{origin}: {what}: {err}")));
        }
        if !out.iter().any(|existing| existing == name) {
            out.push(name.clone());
        }
    }
    Ok(out)
}

fn kept_name(name: &str, toolchain_env: &[String]) -> bool {
    if is_secret_env_name(name) {
        return false;
    }
    BASE_ENV.iter().any(|kept| env_name_eq(name, kept))
        || DEFAULT_TOOLCHAIN_ENV
            .iter()
            .any(|kept| env_name_eq(name, kept))
        || toolchain_env.iter().any(|extra| env_name_eq(extra, name))
}

/// Unix environment names are case-sensitive. Windows names are not, and the
/// process block often stores `Path` rather than `PATH`.
fn env_name_eq(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}
