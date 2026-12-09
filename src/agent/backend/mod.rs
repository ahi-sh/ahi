//! Concrete completion backends (HTTP, session service, SSE, protocols, tool loop)
//! implementing the pure contracts from `ahi-agent`.

mod http;
mod protocol;
pub(crate) mod service;
mod sse;
mod tool_call;
mod tool_loop;

pub(crate) use ahi_agent::{
    parse_selection, ApprovalReply, ApprovalRequest, Caller, ChatRequest, CompletionBackend,
    ProposedAction, ResponseEvent, Selection, ToolDecision,
};
pub(crate) use http::HttpBackend;
#[allow(unused_imports)]
pub(crate) use tool_loop::PREVIEW_LINES;
