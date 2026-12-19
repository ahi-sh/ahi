//! Concrete completion backends (HTTP, SSE, protocols, tool loop)
//! implementing the pure contracts from `ahi-agent`.

mod http;
mod iteration;
mod profile;
mod protocol;
mod sse;
mod tool_call;
mod tool_loop;

use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::Instant;

use crate::directories::Directories;
use crate::error::{Error, Result};
use crate::tool_policy::ActionPolicy;

pub(crate) use ahi_agent::{
    parse_selection, ApprovalReply, ApprovalRequest, Caller, ChatRequest, CompletionBackend,
    ProposedAction, ResponseEvent, Selection, ToolDecision,
};
pub(crate) use http::HttpBackend;
pub(crate) use profile::{
    check_sampling, exec_profile, profile_names, resource_names, selected_profile, task_functions,
    tui_tasks, valid_task, Profile,
};
#[allow(unused_imports)]
pub(crate) use tool_loop::PREVIEW_LINES;

pub(crate) struct BackendConfig {
    pub(crate) state: Directories,
    pub(crate) recorded: bool,
    pub(crate) grants: crate::tool_policy::grants::SessionGrants,
    pub(crate) workdir: PathBuf,
    pub(crate) policy: ActionPolicy,
    pub(crate) scratch: crate::tools::Scratch,
    pub(crate) caller: Caller,
    pub(crate) reads: Vec<String>,
    pub(crate) task: Option<String>,
    pub(crate) profile: Option<String>,
    pub(crate) resolved: Option<crate::agent::backend::Profile>,
    pub(crate) actions: Option<PathBuf>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) delegator: Option<Arc<dyn crate::tools::delegate::LocalDelegator>>,
}

pub(crate) fn completion_backend(config: BackendConfig) -> Box<dyn CompletionBackend + Send> {
    let mut backend = HttpBackend::new(config.state, config.recorded)
        .with_grants(config.grants)
        .in_workspace(config.workdir)
        .with_frozen_policy(config.policy)
        .with_scratch(config.scratch)
        .with_caller(config.caller)
        .with_selection(config.task, config.profile, config.resolved, config.reads)
        .with_actions(config.actions);
    if let Some(deadline) = config.deadline {
        backend = backend.with_deadline(deadline);
    }
    if let Some(delegator) = config.delegator {
        backend = backend.with_local_delegator(delegator);
    }
    Box::new(backend)
}

fn confirm_recording(
    sender: &mpsc::Sender<ResponseEvent>,
    event: fn(ahi_agent::RecordingReply) -> ResponseEvent,
) -> Result<()> {
    let (reply, receipt) = mpsc::channel();
    protocol::emit(sender, event(ahi_agent::RecordingReply::new(reply)))?;
    receipt
        .recv()
        .map_err(|_| Error::new("session closed before recording was confirmed"))?
        .map_err(|message| Error::new(format!("session recording failed: {message}")))
}
