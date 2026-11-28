use crate::tools::hdl::index::{Location, Sources};
use crate::tools::Workspace;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) fn trace(
    work: &Workspace,
    scope: &str,
    config: Option<&str>,
    select: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Value, &'static str> {
    let (tree, mut sources) = Sources::open(work, scope, config)?;
    let mut modules = BTreeMap::new();
    let mut cells: BTreeMap<String, Vec<(String, String, Location)>> = BTreeMap::new();
    let mut pending = vec![(&tree, "")];
    while let Some((node, mut parent)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("HDL analysis cancelled");
        }
        let Some(object) = node.as_object() else {
            continue;
        };
        let field = |key| object.get(key).and_then(Value::as_str).unwrap_or("");
        let kind = field("type");
        if kind == "MODULE" || kind == "CELL" {
            let name = object
                .get("origName")
                .and_then(Value::as_str)
                .unwrap_or_else(|| field("name"));
            if kind == "MODULE" {
                parent = field("addr");
            }
            if let Some(location) = sources.location(field("loc"), name)? {
                if kind == "MODULE" {
                    modules.insert(
                        parent.to_owned(),
                        (name.to_owned(), location, node["level"] == 1),
                    );
                } else {
                    cells.entry(parent.to_owned()).or_default().push((
                        name.to_owned(),
                        field("modp").to_owned(),
                        location,
                    ));
                }
            }
        }
        for list in object.values().filter_map(Value::as_array) {
            pending.extend(list.iter().rev().map(|item| (item, parent)));
        }
    }
    let mut candidates = modules
        .iter()
        .filter(|(_, (name, _, top))| select.map_or(*top, |selected| name == selected));
    let (root, (name, loc, _)) = candidates
        .next()
        .ok_or("selected HDL top is absent from the compiler index")?;
    if candidates.next().is_some() {
        return Err("ambiguous HDL module in the selected build");
    }
    let mut steps = vec![
        json!({"kind":"top","instance":name,"path":loc.file,"line":loc.start.0,"configuration":config}),
    ];
    let mut pending = vec![(root.as_str(), name.clone(), 0)];
    let mut unresolved = Vec::new();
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
                if let Some((module, definition, _)) = modules.get(target) {
                    steps.push(json!({"kind":"instance","instance":instance,"path":site.file,"line":site.start.0,"module":module,"definition":{"path":definition.file,"line":definition.start.0}}));
                    pending.push((target, instance, depth + 1));
                } else {
                    unresolved.push("module definition absent from scoped index");
                }
            }
        }
    }
    Ok(json!({"steps":steps,"unresolved":unresolved}))
}
