use crate::tools::hdl::index::{Location, Sources};
use crate::tools::Workspace;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) fn trace(
    work: &Workspace,
    scope: &str,
    config: Option<&str>,
    query: &super::Query,
    cancel: &AtomicBool,
) -> Result<Value, &'static str> {
    let (tree, mut sources) = Sources::open(work, scope, config)?;
    let mut modules = BTreeMap::new();
    let mut cells: BTreeMap<String, Vec<(String, String, Location)>> = BTreeMap::new();
    let mut pending = vec![(&tree, "", String::new())];
    let mut unresolved = Vec::new();
    while let Some((node, mut parent, mut enclosing)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("HDL analysis cancelled");
        }
        let Some(object) = node.as_object() else {
            continue;
        };
        let field = |key| object.get(key).and_then(Value::as_str).unwrap_or("");
        let kind = field("type");
        if matches!(kind, "GENIF" | "GENFOR" | "GENCASE") {
            unresolved.push("Unelaborated generate construct in compiler index");
            continue;
        }
        if kind == "GENBLOCK" && !field("name").is_empty() {
            enclosing.push_str(field("name"));
            enclosing.push('.');
        }
        if kind == "MODULE" || kind == "CELL" {
            let name = object
                .get("origName")
                .and_then(Value::as_str)
                .unwrap_or_else(|| field("name"));
            if kind == "MODULE" {
                parent = field("addr");
                enclosing.clear();
            }
            if let Some(location) = sources.location(field("loc"), name)? {
                if kind == "MODULE" {
                    modules.insert(
                        parent.to_owned(),
                        (name.to_owned(), location, node["level"] == 1),
                    );
                } else {
                    cells.entry(parent.to_owned()).or_default().push((
                        format!("{enclosing}{name}"),
                        field("modp").to_owned(),
                        location,
                    ));
                }
            } else if kind == "CELL"
                && modules.contains_key(parent)
                && !unresolved.contains(&"Instance site absent from scoped source")
            {
                unresolved.push("Instance site absent from scoped source");
            }
        }
        for list in object.values().filter_map(Value::as_array) {
            pending.extend(
                list.iter()
                    .rev()
                    .map(|item| (item, parent, enclosing.clone())),
            );
        }
    }
    let mut selected = query.select.as_deref();
    if !query.argv.is_empty() {
        let tool = std::path::Path::new(&query.argv[0])
            .file_stem()
            .and_then(|s| s.to_str());
        let flags: &[&str] = match tool {
            Some("verilator") => &["--top-module", "-top-module", "--top"],
            Some("iverilog") => &["-s"],
            _ => {
                return Err(
                    "HDL invocation unavailable; supply the selected Verilator tree and top",
                )
            }
        };
        let mut args = query.argv[1..].iter();
        let mut invocation_top = None;
        while let Some(arg) = args.next() {
            if flags.contains(&arg.as_str()) {
                let top = args
                    .next()
                    .ok_or("HDL invocation is missing the selected top name")?
                    .as_str();
                if invocation_top
                    .replace(top)
                    .is_some_and(|prior| prior != top)
                {
                    return Err("ambiguous HDL invocation top");
                }
            }
        }
        let top = invocation_top
            .ok_or("HDL invocation requires an explicit top to compare with the compiler index")?;
        if selected.is_some_and(|name| name != top) {
            return Err("HDL invocation conflicts with the selected top");
        }
        selected = Some(top);
    }
    let mut candidates = modules
        .iter()
        .filter(|(_, (name, _, top))| *top && selected.is_none_or(|selected| name == selected));
    let (root, (name, loc, _)) = candidates
        .next()
        .ok_or("selected HDL top is absent from the compiler index")?;
    if candidates.next().is_some() {
        return Err("ambiguous HDL module in the selected build");
    }
    let config = config.map(|path| {
        if scope.is_empty() {
            path.to_owned()
        } else {
            format!("{scope}/{path}")
        }
    });
    let mut steps = vec![
        json!({"kind":"top","instance":name,"path":loc.file,"line":loc.start.0,"configuration":config,"requested_argv":query.argv,"evidence":"Top and instances from the selected Verilator index"}),
    ];
    let mut pending = vec![(root.as_str(), name.clone(), 0)];
    let requested = query.symbol.as_ref().map(|symbol| {
        if symbol.starts_with(&format!("{name}.")) {
            symbol.clone()
        } else {
            format!("{name}.{symbol}")
        }
    });
    let mut found = false;
    while let Some((parent, hierarchy, depth)) = pending.pop() {
        if depth >= 64 || steps.len() >= 500 {
            unresolved.push("hierarchy limit reached");
            break;
        }
        if let Some(cells) = cells.get(parent) {
            for (cell, target, site) in cells {
                if steps.len() >= 500 {
                    unresolved.push("hierarchy limit reached");
                    break;
                }
                let instance = format!("{hierarchy}.{cell}");
                if let Some(requested) = &requested {
                    if requested == &instance {
                        found = true;
                    } else if !requested.starts_with(&format!("{instance}.")) {
                        continue;
                    }
                }
                if let Some((module, definition, _)) = modules.get(target) {
                    steps.push(json!({"kind":"instance","instance":instance,"path":site.file,"line":site.start.0,"column":site.start.1,"module":module,"definition":{"path":definition.file,"line":definition.start.0,"column":definition.start.1}}));
                    pending.push((target, instance, depth + 1));
                } else {
                    unresolved.push("module definition absent from scoped index");
                }
            }
        }
    }
    if requested.is_some() && !found {
        unresolved.push("Selected instance path is absent from the compiler index");
    }
    Ok(json!({"steps":steps,"unresolved":unresolved}))
}
