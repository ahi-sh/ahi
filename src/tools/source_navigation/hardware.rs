mod hierarchy;
mod outline;

use super::{evidence_path, read_source, OutlineReport, Query, Value, Workspace};
use std::sync::atomic::AtomicBool;

pub(super) fn outline_file(
    work: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<OutlineReport, &'static str> {
    let file = query
        .source
        .as_deref()
        .ok_or("outline requires an HDL source file")?;
    let text = read_source(work, scope, file)?;
    let path = evidence_path(scope, file);
    outline::outline(&path, &text)
}

pub(super) fn trace_entry(
    work: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<Value, &'static str> {
    hierarchy::trace(work, scope, query.config.as_deref(), query, cancel)
}
