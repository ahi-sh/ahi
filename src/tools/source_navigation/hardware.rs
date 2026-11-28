mod hierarchy;
mod outline;

use super::{read_source, Operation, Query, Value, Workspace};
use std::sync::atomic::AtomicBool;

pub(super) fn inspect(
    work: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<Value, &'static str> {
    match query.operation {
        Operation::Outline => {
            let file = query
                .source
                .as_deref()
                .ok_or("outline requires an HDL source file")?;
            let text = read_source(work, scope, file)?;
            let path = if scope.is_empty() {
                file.to_owned()
            } else {
                format!("{scope}/{file}")
            };
            outline::outline(&path, &text)
        }
        Operation::Entry => hierarchy::trace(
            work,
            scope,
            query.config.as_deref(),
            query.select.as_deref(),
            cancel,
        ),
    }
}
