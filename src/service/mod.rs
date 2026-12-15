//! Session protocol and read-only projections for connected clients.
pub(crate) mod client;
pub(crate) mod via;
pub(crate) mod wire;

pub(crate) use crate::agent::runtime::{
    Event, Runtime, RuntimeError as ServiceError, RuntimeResult as ServiceResult, Submitted,
    TurnRequest, CANCEL_GRACE, GRACE,
};
use serde_json::{json, Value};

impl Runtime {
    pub(crate) fn list_sessions(&self) -> ServiceResult<Vec<Value>> {
        let rows = self.summaries()?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let mut object = row.header.to_json();
                object["entries"] = json!(row.entries);
                object["turns"] = json!(row.turns);
                if let Some((run_id, status)) = row.last_turn {
                    object["last_status"] = json!(status.as_str());
                    object["last_run_id"] = json!(run_id);
                }
                object
            })
            .collect())
    }

    pub(crate) fn session_info(&self, id: &str) -> ServiceResult<Value> {
        self.inspect(id, |session, open| {
            let settings = session.settings();
            json!({
                "header": session.header().to_json(),
                "tip": session.tip(),
                "active_parent": session.active_parent(),
                "settings": {"gateway": settings.gateway, "model": settings.model, "thinking": settings.thinking},
                "open_run_id": open,
            })
        })
    }

    pub(crate) fn entries(
        &self,
        id: &str,
        after: u64,
        branch: Option<u64>,
    ) -> ServiceResult<Vec<Value>> {
        self.inspect(id, |session, _| match branch {
            Some(seq) => session
                .path_to_root(Some(seq))
                .into_iter()
                .map(|entry| entry.to_json())
                .collect(),
            None => session
                .entries_after(after)
                .iter()
                .map(|entry| entry.to_json())
                .collect(),
        })
    }
}
