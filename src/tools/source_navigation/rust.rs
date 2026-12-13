use super::{evidence_path, read_source, OutlineDeclaration, OutlineReport, Query, Workspace};
use proc_macro2::Span;
use serde_json::{json, Value};
use syn::spanned::Spanned;
use syn::{ImplItem, Item, TraitItem};

mod target;

pub(super) fn outline_file(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<OutlineReport, &'static str> {
    let path = query
        .source
        .as_deref()
        .ok_or("Rust outline requires a source")?;
    let source = read_source(workspace, scope, path)?;
    let file = parse(&source)?;
    let reported = evidence_path(scope, path);
    let mut declarations = Vec::new();
    outline(&file.items, &source, &reported, None, &mut declarations);
    Ok(OutlineReport {
        path: reported,
        declarations,
        offset: None,
        next_offset: None,
        available_symbols: Vec::new(),
    })
}

pub(super) fn trace_entry(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<Value, &'static str> {
    target::inspect(workspace, scope, query)
}

fn parse(source: &str) -> Result<syn::File, &'static str> {
    syn::parse_file(source).map_err(|_| "Rust parser could not parse the selected source")
}

fn declaration(
    kind: &str,
    name: &str,
    parent: Option<&str>,
    path: &str,
    span: Span,
) -> OutlineDeclaration {
    OutlineDeclaration {
        kind: kind.to_owned(),
        name: name.to_owned(),
        parent: parent.map(str::to_owned),
        module: None,
        path: path.to_owned(),
        start_line: span.start().line,
        end_line: span.end().line,
    }
}

fn outline(
    items: &[Item],
    source: &str,
    path: &str,
    parent: Option<&str>,
    result: &mut Vec<OutlineDeclaration>,
) {
    for item in items {
        let (kind, name) = match item {
            Item::Mod(d) => ("module", d.ident.to_string()),
            Item::Struct(d) => ("struct", d.ident.to_string()),
            Item::Enum(d) => ("enum", d.ident.to_string()),
            Item::Union(d) => ("union", d.ident.to_string()),
            Item::Trait(d) => ("trait", d.ident.to_string()),
            Item::Type(d) => ("type", d.ident.to_string()),
            Item::Fn(d) => ("function", d.sig.ident.to_string()),
            Item::Const(d) => ("constant", d.ident.to_string()),
            Item::Static(d) => ("static", d.ident.to_string()),
            Item::Impl(d) => {
                let ty = source.get(d.self_ty.span().byte_range()).unwrap_or("?");
                let name = match &d.trait_ {
                    Some((path, _)) => format!(
                        "impl {} for {ty}",
                        source.get(path.span().byte_range()).unwrap_or("?")
                    ),
                    None => format!("impl {ty}"),
                };
                ("impl", name)
            }
            _ => continue,
        };
        result.push(declaration(kind, &name, parent, path, item.span()));
        let qualified = parent.map(|p| format!("{p}::{name}")).unwrap_or(name);
        match item {
            Item::Mod(d) => {
                if let Some((_, items)) = &d.content {
                    outline(items, source, path, Some(&qualified), result);
                }
            }
            Item::Impl(d) => {
                for member in &d.items {
                    let (kind, ident) = match member {
                        ImplItem::Fn(m) => ("method", &m.sig.ident),
                        ImplItem::Type(m) => ("type", &m.ident),
                        ImplItem::Const(m) => ("constant", &m.ident),
                        _ => continue,
                    };
                    result.push(declaration(
                        kind,
                        &ident.to_string(),
                        Some(&qualified),
                        path,
                        member.span(),
                    ));
                }
            }
            Item::Trait(d) => {
                for member in &d.items {
                    let (kind, ident) = match member {
                        TraitItem::Fn(m) => ("method", &m.sig.ident),
                        TraitItem::Type(m) => ("type", &m.ident),
                        TraitItem::Const(m) => ("constant", &m.ident),
                        _ => continue,
                    };
                    result.push(declaration(
                        kind,
                        &ident.to_string(),
                        Some(&qualified),
                        path,
                        member.span(),
                    ));
                }
            }
            _ => {}
        }
    }
}

fn beside(path: &str, relative: &str) -> Result<String, &'static str> {
    let name = super::super::normalize_relative_path(relative)
        .filter(|p| !p.is_empty())
        .ok_or("invalid Rust source path below selected scope")?;
    Ok(match path.rsplit_once('/') {
        Some((directory, _)) => format!("{directory}/{name}"),
        None => name,
    })
}

fn guarded(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
}

fn source_calls(
    workspace: &Workspace,
    scope: &str,
    root: &str,
    file: &syn::File,
    entry: &syn::ItemFn,
    steps: &mut Vec<Value>,
    unresolved: &mut Vec<Value>,
) {
    for stmt in &entry.block.stmts {
        let syn::Stmt::Expr(syn::Expr::Call(call), _) = stmt else {
            continue;
        };
        let syn::Expr::Path(path) = call.func.as_ref() else {
            continue;
        };
        let parts: Vec<_> = path
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let rooted = parts.first().is_some_and(|name| name == "crate");
        let parts = if rooted {
            &parts[1..]
        } else {
            parts.as_slice()
        };
        let [module, name] = parts else { continue };
        let line = call.span().start().line;
        let destination = if path.path.leading_colon.is_some() || guarded(&call.attrs) {
            Err("Externally qualified or conditional call cannot be resolved from this source")
        } else if !rooted
            && entry
                .block
                .stmts
                .iter()
                .any(|stmt| matches!(stmt, syn::Stmt::Item(_) | syn::Stmt::Macro(_)))
        {
            Err("Block-local items or macros can change module name resolution")
        } else {
            module_definition(workspace, scope, root, file, module, name)
        };
        steps.push(json!({"path":evidence_path(scope,root),"line":line,"kind":"call","name":parts.join("::")}));
        match destination {
            Ok((module_line, target, line)) => {
                steps.push(json!({"path":evidence_path(scope,root),"line":module_line,"kind":"module","name":module}));
                steps.push(json!({"path":evidence_path(scope,&target),"line":line,"kind":"function","name":name}));
            }
            Err(reason) => unresolved
                .push(json!({"path":evidence_path(scope,root),"line":line,"reason":reason})),
        }
        return;
    }
    if !entry.block.stmts.is_empty() {
        unresolved.push(json!({"path":evidence_path(scope,root),"line":entry.sig.ident.span().start().line,"reason":"No direct two-segment module function call was resolved in the main block"}));
    }
}

fn module_definition(
    workspace: &Workspace,
    scope: &str,
    root: &str,
    file: &syn::File,
    module: &str,
    name: &str,
) -> Result<(usize, String, usize), &'static str> {
    let mut modules = file.items.iter().filter_map(|item| match item {
        Item::Mod(m) if m.ident == module => Some(m),
        _ => None,
    });
    let item = modules.next().ok_or("Module declaration is unresolved")?;
    if modules.next().is_some() || guarded(&item.attrs) {
        return Err("Module declaration depends on configuration");
    }
    let module_line = item.ident.span().start().line;
    let (path, items) = if let Some((_, items)) = &item.content {
        (root.to_owned(), items.clone())
    } else {
        let candidates = if let Some(attr) = item.attrs.iter().find(|a| a.path().is_ident("path")) {
            let syn::Meta::NameValue(value) = &attr.meta else {
                return Err("Nonliteral module path");
            };
            let syn::Expr::Lit(value) = &value.value else {
                return Err("Nonliteral module path");
            };
            let syn::Lit::Str(value) = &value.lit else {
                return Err("Nonliteral module path");
            };
            vec![value.value()]
        } else {
            vec![format!("{module}.rs"), format!("{module}/mod.rs")]
        };
        let mut found = None;
        for candidate in candidates {
            let path = beside(root, &candidate)?;
            if let Ok(text) = read_source(workspace, scope, &path) {
                if found.is_some() {
                    return Err("Multiple module file candidates");
                }
                found = Some((path, parse(&text)?.items));
            }
        }
        found.ok_or("Module source is unavailable")?
    };
    let mut funcs = items.iter().filter_map(|item| match item {
        Item::Fn(f) if f.sig.ident == name => Some(f),
        _ => None,
    });
    let f = funcs.next().ok_or("Function definition is unresolved")?;
    if funcs.next().is_some() || guarded(&f.attrs) {
        return Err("Function definition depends on configuration");
    }
    Ok((module_line, path, f.sig.ident.span().start().line))
}
