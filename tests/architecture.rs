//! Architectural dependency-boundary guard for `src/`.
//!
//! Enforces the Dependency Rules documented in `docs/MODULE_STRUCTURE.md`
//! (issue #98) directly on the Rust syntax tree using `syn` and `proc-macro2`.
//!
//! Existing pre-migration cross-boundary edges are recorded in
//! `KNOWN_MIGRATION_DEBT` as a strict two-way ratchet:
//! - Adding any new forbidden import fails this test immediately.
//! - Removing a tracked violation requires deleting its entry here, ensuring
//!   architectural debt shrinks monotonically to zero.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, TokenTree};
use syn::spanned::Spanned;
use syn::{Attribute, Item, Meta};

/// Tracked cross-boundary migration debt (currently empty — all 27 Phase-1
/// edges have been resolved). Do not add entries here; fix violations directly.
const KNOWN_MIGRATION_DEBT: &[(&str, &str)] = &[];

const NON_UI_MODULES: &[&str] = &[
    "agent",
    "dev",
    "directories",
    "error",
    "exec",
    "harness",
    "osc7501",
    "precommit",
    "sandbox",
    "session",
    "skills",
    "system_prompt",
    "terminal_host",
    "tool_policy",
    "tools",
    "update",
    "util",
    "yaml_safe",
];

const LEAF_MODULES: &[&str] = &[
    "directories",
    "error",
    "execution",
    "osc7501",
    "system_prompt",
    "util",
    "yaml_safe",
];

const HIGH_LEVEL_MODULES: &[&str] = &[
    "chat",
    "cli",
    "dev",
    "exec",
    "harness",
    "precommit",
    "session",
    "skills",
    "terminal_host",
    "tool_policy",
    "tools",
    "tui",
    "update",
];

fn forbidden_reason(source_mod: &str, target_mod: &str) -> Option<&'static str> {
    if matches!(target_mod, "serve" | "service") {
        return Some("Rule 8: local sessions must use the runtime without a session service");
    }
    if source_mod == target_mod {
        return None;
    }
    if NON_UI_MODULES.contains(&source_mod) && matches!(target_mod, "chat" | "tui") {
        return Some("Rule 1/4: non-UI modules must not import `chat` or `tui`");
    }
    if !matches!(source_mod, "precommit" | "cli") && target_mod == "precommit" {
        return Some("Rule 2: non-precommit modules must not import `precommit`");
    }
    if source_mod == "tool_policy" && matches!(target_mod, "tools" | "delegation") {
        return Some("Rule 3: `tool_policy` must not depend on `tools` or `delegation`");
    }
    if source_mod == "terminal_host"
        && matches!(
            target_mod,
            "chat" | "tui" | "session" | "delegation" | "osc7501"
        )
    {
        return Some("Rule 9: `terminal_host` must stay isolated from UI, sessions, and status");
    }
    if LEAF_MODULES.contains(&source_mod) && HIGH_LEVEL_MODULES.contains(&target_mod) {
        return Some("Leaf utility/config modules must not import application subsystems");
    }
    None
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read src directory")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("tests") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            out.push(path);
        }
    }
}

fn is_cfg_test_attr(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let Meta::List(list) = &attr.meta else {
        return false;
    };
    list.tokens
        .to_string()
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|tok| tok == "test")
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn collect_cfg_test_line_ranges(items: &[Item], ranges: &mut Vec<(usize, usize)>) {
    for item in items {
        if item_attrs(item).iter().any(is_cfg_test_attr) {
            let span = item.span();
            ranges.push((span.start().line, span.end().line));
            continue;
        }
        if let Item::Mod(module) = item {
            if let Some((_, nested)) = &module.content {
                collect_cfg_test_line_ranges(nested, ranges);
            }
        }
    }
}

fn line_in_ranges(line: usize, ranges: &[(usize, usize)]) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| line >= start && line <= end)
}

fn collect_crate_targets_in_stream(
    stream: proc_macro2::TokenStream,
    test_ranges: &[(usize, usize)],
    targets: &mut BTreeSet<String>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        let line = tokens[i].span().start().line;
        if line_in_ranges(line, test_ranges) {
            i += 1;
            continue;
        }
        match &tokens[i] {
            TokenTree::Ident(ident) if ident == "crate" => {
                // Match `crate :: <ident>` or `crate :: { <ident>... }`
                if i + 3 < tokens.len()
                    && matches!(&tokens[i + 1], TokenTree::Punct(p) if p.as_char() == ':')
                    && matches!(&tokens[i + 2], TokenTree::Punct(p) if p.as_char() == ':')
                {
                    match &tokens[i + 3] {
                        TokenTree::Ident(target) => {
                            targets.insert(target.to_string());
                            i += 4;
                            continue;
                        }
                        TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                            collect_braced_roots(group.stream(), targets);
                            i += 4;
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            TokenTree::Group(group) => {
                collect_crate_targets_in_stream(group.stream(), test_ranges, targets);
            }
            _ => {}
        }
        i += 1;
    }
}

/// Extract top-level module names from `use crate::{a::x, b::{y, z}, c};`.
fn collect_braced_roots(stream: proc_macro2::TokenStream, targets: &mut BTreeSet<String>) {
    let mut expect_root = true;
    for token in stream {
        match token {
            TokenTree::Ident(ident) if expect_root => {
                targets.insert(ident.to_string());
                expect_root = false;
            }
            TokenTree::Punct(punct) if punct.as_char() == ',' => {
                expect_root = true;
            }
            _ => {}
        }
    }
}

#[test]
fn module_dependency_rules_match_ratcheted_baseline() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src_dir = root.join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);

    let mut observed: BTreeSet<(String, String, &'static str)> = BTreeSet::new();

    for path in files {
        let rel = path
            .strip_prefix(root)
            .expect("path inside repo")
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "src/lib.rs" || rel == "src/main.rs" {
            continue;
        }
        let source_mod = rel
            .strip_prefix("src/")
            .expect("under src/")
            .split('/')
            .next()
            .expect("top-level module")
            .trim_end_matches(".rs");

        let source = fs::read_to_string(&path).expect("read Rust source file");
        let parsed = syn::parse_file(&source)
            .unwrap_or_else(|err| panic!("failed to parse {rel} with syn: {err}"));
        let mut test_ranges = Vec::new();
        collect_cfg_test_line_ranges(&parsed.items, &mut test_ranges);

        let stream: proc_macro2::TokenStream = source
            .parse()
            .unwrap_or_else(|err| panic!("failed to tokenize {rel}: {err}"));
        let mut targets = BTreeSet::new();
        collect_crate_targets_in_stream(stream, &test_ranges, &mut targets);

        for target in targets {
            if let Some(reason) = forbidden_reason(source_mod, &target) {
                observed.insert((rel.clone(), target, reason));
            }
        }
    }

    let expected: BTreeSet<(String, String)> = KNOWN_MIGRATION_DEBT
        .iter()
        .map(|&(file, target)| (file.to_string(), target.to_string()))
        .collect();
    let observed_pairs: BTreeSet<(String, String)> = observed
        .iter()
        .map(|(file, target, _)| (file.clone(), target.clone()))
        .collect();

    let new_violations: Vec<String> = observed
        .iter()
        .filter(|(file, target, _)| !expected.contains(&(file.clone(), target.clone())))
        .map(|(file, target, reason)| format!("  - {file} -> crate::{target} ({reason})"))
        .collect();

    let resolved_debt: Vec<String> = expected
        .iter()
        .filter(|pair| !observed_pairs.contains(*pair))
        .map(|(file, target)| format!("  - ({file:?}, {target:?})"))
        .collect();

    assert!(
        new_violations.is_empty() && resolved_debt.is_empty(),
        "Architecture boundary check failed (see docs/MODULE_STRUCTURE.md):\n{}{}",
        if new_violations.is_empty() {
            String::new()
        } else {
            format!(
                "\nNew forbidden cross-module imports (must be fixed, not added to debt):\n{}\n",
                new_violations.join("\n")
            )
        },
        if resolved_debt.is_empty() {
            String::new()
        } else {
            format!(
                "\nResolved migration debt entries (remove these from KNOWN_MIGRATION_DEBT in tests/architecture.rs):\n{}\n",
                resolved_debt.join("\n")
            )
        }
    );
}

/// Pure/domain workspace crates must never pull in HTTP, Git, TUI, CLI, or OS-unsafe crates.
const FORBIDDEN_PURE_CRATE_DEPS: &[&str] = &[
    "ahi-unix",
    "ahi-win32",
    "clap",
    "crossterm",
    "git2",
    "ratatui-core",
    "ratatui-crossterm",
    "rustix",
    "rustls",
    "ureq",
];

/// Platform crates that are explicitly permitted to hold audited `unsafe` blocks.
const UNSAFE_ALLOWED_CRATES: &[&str] = &["ahi-unix", "ahi-win32"];

/// Pure domain / tool / policy / runtime crates that must stay zero-UI, zero-HTTP,
/// zero-Git, zero-CLI, and enforce workspace lints + `deny(clippy::unwrap_used)`.
fn is_pure_domain_crate(crate_name: &str) -> bool {
    matches!(crate_name, "ahi-policy" | "ahi-agent" | "ahi-ip")
        || crate_name.starts_with("ahi-tools-")
}

#[test]
fn workspace_member_crates_enforce_safety_and_dependency_invariants() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root_manifest_text =
        fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let root_manifest: toml::Value =
        toml::from_str(&root_manifest_text).expect("parse root Cargo.toml");
    let workspace_members: BTreeSet<String> = root_manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .expect("root [workspace] members")
        .iter()
        .filter_map(toml::Value::as_str)
        .map(str::to_owned)
        .collect();

    let mut crate_dirs: Vec<PathBuf> = fs::read_dir(root.join("crates"))
        .expect("read crates/")
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.is_dir() && path.join("Cargo.toml").is_file())
        .collect();
    crate_dirs.sort();
    assert!(
        !crate_dirs.is_empty(),
        "expected member crates under crates/"
    );

    let mut violations: Vec<String> = Vec::new();

    for dir in crate_dirs {
        let rel_dir = dir
            .strip_prefix(root)
            .expect("under repo root")
            .to_string_lossy()
            .replace('\\', "/");
        if !workspace_members.contains(&rel_dir) {
            violations.push(format!(
                "{rel_dir}: not listed in root Cargo.toml [workspace].members"
            ));
        }

        let manifest_text =
            fs::read_to_string(dir.join("Cargo.toml")).expect("read member Cargo.toml");
        let manifest: toml::Value = toml::from_str(&manifest_text)
            .unwrap_or_else(|e| panic!("parse {rel_dir}/Cargo.toml: {e}"));
        let pkg = manifest
            .get("package")
            .and_then(toml::Value::as_table)
            .expect("member [package]");
        let name = pkg
            .get("name")
            .and_then(toml::Value::as_str)
            .expect("member package.name");

        if pkg.get("rust-version").and_then(toml::Value::as_str) != Some("1.88") {
            violations.push(format!("{name}: must pin `rust-version = \"1.88\"`"));
        }
        if pkg.get("license").and_then(toml::Value::as_str) != Some("MIT") {
            violations.push(format!("{name}: must declare `license = \"MIT\"`"));
        }
        if is_pure_domain_crate(name)
            && manifest
                .get("lints")
                .and_then(|l| l.get("workspace"))
                .and_then(toml::Value::as_bool)
                != Some(true)
        {
            violations.push(format!("{name}: must set `[lints] workspace = true`"));
        }

        // Check dependency pin hygiene and pure-crate isolation across [dependencies] and [dev-dependencies].
        for section in ["dependencies", "dev-dependencies"] {
            let Some(deps) = manifest.get(section).and_then(toml::Value::as_table) else {
                continue;
            };
            for (dep_name, spec) in deps {
                let version = match spec {
                    toml::Value::String(s) => Some(s.as_str()),
                    toml::Value::Table(t) => t.get("version").and_then(toml::Value::as_str),
                    _ => None,
                };
                if let Some(ver) = version {
                    if !ver.starts_with('=') {
                        violations.push(format!(
                            "{name} [{section}]: dependency `{dep_name}` version `{ver}` must use an exact `=x.y.z` pin"
                        ));
                    }
                }
                if section == "dependencies"
                    && is_pure_domain_crate(name)
                    && FORBIDDEN_PURE_CRATE_DEPS.contains(&dep_name.as_str())
                {
                    violations.push(format!(
                        "{name}: pure domain crate must not depend on `{dep_name}`"
                    ));
                }
            }
        }

        // Check `#![forbid(unsafe_code)]` and `#![cfg_attr(not(test), deny(clippy::unwrap_used))]`.
        let lib_rs = fs::read_to_string(dir.join("src/lib.rs"))
            .unwrap_or_else(|e| panic!("read {rel_dir}/src/lib.rs: {e}"));
        if !UNSAFE_ALLOWED_CRATES.contains(&name)
            && name != "ahi-widgets"
            && !lib_rs.contains("#![forbid(unsafe_code)]")
        {
            violations.push(format!(
                "{name}: src/lib.rs must declare `#![forbid(unsafe_code)]`"
            ));
        }
        if is_pure_domain_crate(name) && !lib_rs.contains("deny(clippy::unwrap_used)") {
            violations.push(format!(
                "{name}: src/lib.rs must deny `clippy::unwrap_used` in production builds"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Workspace member crate invariant check failed:\n  - {}",
        violations.join("\n  - ")
    );
}
