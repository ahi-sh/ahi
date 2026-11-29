use super::{beside, evidence_path, guarded, parse, read_source, source_calls, Query, Workspace};
use serde::Deserialize;
use serde_json::{json, Value};
use syn::Item;
use toml::Spanned;

#[derive(Deserialize)]
struct Manifest {
    package: Package,
    #[serde(default)]
    bin: Vec<Binary>,
}
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Package {
    name: Spanned<String>,
    default_run: Option<Spanned<String>>,
    autobins: Option<bool>,
}
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Binary {
    name: Spanned<String>,
    path: Option<Spanned<String>>,
    #[serde(default)]
    required_features: Vec<String>,
}

pub(super) fn inspect(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<Value, &'static str> {
    if query
        .symbol
        .as_deref()
        .is_some_and(|symbol| symbol != "main")
    {
        return Err("Rust entry tracing supports the selected binary main function");
    }
    let mut selected = query.select.as_deref();
    let mut manifest = query.config.as_deref();
    if !query.argv.is_empty() {
        if !query.argv.starts_with(&["cargo".into(), "run".into()]) {
            return Err("Rust entry requires a selected binary or cargo run invocation");
        }
        let mut args = query.argv[2..].iter().map(String::as_str);
        while let Some(arg) = args.next() {
            if arg == "--" {
                break;
            }
            if matches!(arg, "--offline" | "--locked" | "--release" | "--frozen") {
                continue;
            }
            let (name, value) = if let Some(pair) = arg.split_once('=') {
                pair
            } else {
                (arg, args.next().ok_or("missing Cargo selection argument")?)
            };
            let slot = match name {
                "--bin" => &mut selected,
                "--manifest-path" => &mut manifest,
                _ => return Err("unsupported Cargo invocation; select the binary explicitly"),
            };
            if slot.is_some_and(|old| old != value) {
                return Err("conflicting Cargo target or manifest selections");
            }
            *slot = Some(value);
        }
    }
    let config = manifest.unwrap_or("Cargo.toml");
    let raw = read_source(workspace, scope, config)?;
    let model: Manifest = toml::from_str(&raw).map_err(|_| {
        "expected a Cargo package manifest; select the member manifest for a workspace"
    })?;
    let package = &model.package;
    let selected = selected
        .or_else(|| package.default_run.as_ref().map(|v| v.get_ref().as_str()))
        .ok_or("select a Cargo binary with select or --bin when the manifest has no default-run")?;
    if selected.is_empty() || selected.contains(['/', '\\']) || selected == "." || selected == ".."
    {
        return Err("invalid Cargo binary name");
    }
    let mut declarations = model
        .bin
        .iter()
        .filter(|bin| bin.name.get_ref() == selected);
    let bin = declarations.next();
    if declarations.next().is_some() {
        return Err("ambiguous Cargo binary declaration");
    }
    let location = bin
        .map(|v| v.name.span().start)
        .or_else(|| {
            package
                .default_run
                .as_ref()
                .filter(|v| v.get_ref() == selected)
                .map(|v| v.span().start)
        })
        .unwrap_or(package.name.span().start);
    let line = 1 + raw.as_bytes()[..location]
        .iter()
        .filter(|b| **b == b'\n')
        .count();
    let mut steps = vec![
        json!({"path":evidence_path(scope,config),"line":line,"kind":"cargo_binary","name":selected,"selection":if bin.is_some(){"[[bin]]"}else{"Cargo automatic binary discovery"}}),
    ];
    let mut unresolved = Vec::new();
    if bin.is_none() && package.autobins == Some(false) {
        return Err("automatic Cargo binary discovery is disabled");
    }
    if let Some(bin) = bin.filter(|b| !b.required_features.is_empty()) {
        unresolved.push(json!({"path":evidence_path(scope,config),"line":line,"reason":"Binary availability depends on required-features","features":bin.required_features}));
    }
    let candidates = if let Some(path) = bin.and_then(|b| b.path.as_ref()) {
        vec![path.get_ref().clone()]
    } else {
        let mut names = vec![
            format!("src/bin/{selected}.rs"),
            format!("src/bin/{selected}/main.rs"),
        ];
        if package.name.get_ref() == selected {
            names.push("src/main.rs".into());
        }
        names
    };
    let mut source = None;
    for candidate in candidates {
        let path = beside(config, &candidate)?;
        if let Ok(text) = read_source(workspace, scope, &path) {
            if source.is_some() {
                return Err("multiple source files match the Cargo binary");
            }
            source = Some((path, text));
        }
    }
    let (root, text) = source.ok_or("selected Cargo binary source is unavailable")?;
    if query.source.as_ref().is_some_and(|p| p != &root) {
        return Err("specified source does not match the selected Cargo binary");
    }
    steps.push(
        json!({"path":evidence_path(scope,&root),"line":1,"kind":"crate_root","name":selected}),
    );
    let file = parse(&text)?;
    let mut mains = file.items.iter().filter_map(|item| match item {
        Item::Fn(f) if f.sig.ident == "main" => Some(f),
        _ => None,
    });
    if let Some(f) = mains.next().filter(|f| {
        mains.next().is_none()
            && !guarded(&f.attrs)
            && !guarded(&file.attrs)
            && !file.attrs.iter().any(|a| a.path().is_ident("no_main"))
    }) {
        steps.push(json!({"path":evidence_path(scope,&root),"line":f.sig.ident.span().start().line,"kind":"function","name":"main"}));
        source_calls(
            workspace,
            scope,
            &root,
            &file,
            f,
            &mut steps,
            &mut unresolved,
        );
    } else {
        unresolved.push(json!({"path":evidence_path(scope,&root),"reason":"No unique unconditional main function"}));
    }
    Ok(json!({"steps":steps,"unresolved":unresolved}))
}
