use std::path::{Path, PathBuf};

use serde_json::json;

use crate::system_prompt::DiscoveryPaths;

const GRAMMAR: &str = "AHI_SYSTEMVERILOG_GRAMMAR";
const UNAVAILABLE: &str =
    "SystemVerilog grammar unavailable: set AHI_SYSTEMVERILOG_GRAMMAR to an absolute native library path on the serving host. See `ahi tools setup`.";
const REPOSITORY_PATH: &str =
    "SystemVerilog grammar must be outside the launch and search repositories";

pub(super) fn configuration(
    workspace_root: &Path,
    search_directory: &Path,
    pattern: &str,
    replacement: Option<&str>,
    metavariable_prefix: &str,
) -> Result<String, &'static str> {
    let library = PathBuf::from(std::env::var_os(GRAMMAR).ok_or(UNAVAILABLE)?);
    if !library.is_absolute() {
        return Err(UNAVAILABLE);
    }
    let target = library.canonicalize().map_err(|_| UNAVAILABLE)?;
    if !target.is_file() {
        return Err(UNAVAILABLE);
    }
    for directory in [workspace_root, search_directory] {
        let repository = DiscoveryPaths::discover(directory, None)
            .map_err(|_| "cannot determine repository for SystemVerilog grammar selection")?
            .repository
            .canonicalize()
            .map_err(|_| "cannot resolve repository for SystemVerilog grammar selection")?;
        if target.starts_with(&repository) || library.starts_with(&repository) {
            return Err(REPOSITORY_PATH);
        }
        for ancestor in library.parent().into_iter().flat_map(Path::ancestors) {
            if ancestor
                .canonicalize()
                .map_err(|_| UNAVAILABLE)?
                .starts_with(&repository)
            {
                return Err(REPOSITORY_PATH);
            }
        }
    }
    let path = target
        .to_str()
        .ok_or("SystemVerilog grammar path must be valid Unicode")?;
    let inputs = [pattern, replacement.unwrap_or_default()];
    // ast-grep recognizes the expanded spelling in literal syntax nodes as well as captures.
    let expando = ('a'..='z').find(|&letter| {
        inputs.iter().all(|input| {
            input.match_indices(letter).all(|(offset, _)| {
                let rest = &input[offset + 1..];
                let next = rest.as_bytes().first();
                !next.is_some_and(|b| b.is_ascii_uppercase() || *b == b'_')
                    && !rest.starts_with(metavariable_prefix)
                    && !rest.strip_prefix(letter).is_some_and(|tail| tail.starts_with(letter))
            })
        })
    }).or_else(|| {
        ('A'..='Z').chain(['_']).find(|&letter| inputs.iter().all(|input| !input.contains(letter)))
    }).ok_or("SystemVerilog pattern and replacement conflict with every ast-grep identifier prefix; narrow the pattern or its context")?;
    Ok(json!({
        "ruleDirs": [],
        "customLanguages": {"systemverilog": {
            "libraryPath": path,
            "extensions": ["v", "vh", "sv", "svh"],
            "languageSymbol": "tree_sitter_systemverilog",
            "metaVarChar": metavariable_prefix,
            "expandoChar": expando
        }}
    })
    .to_string())
}
