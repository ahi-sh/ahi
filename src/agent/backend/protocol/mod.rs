//! Wire protocols: request serialization, stream decoding, and tool schemas.
//!
//! The turn loop in `iteration.rs` is protocol-neutral. Each protocol supplies the
//! three things it needs: a request body for a transcript, a stream reader
//! that yields exactly one `StreamOutcome`, and its tool-definition shape.
//! Policy, approval, execution, and result accounting live outside this module.

pub(super) mod anthropic;
pub(super) mod chat_completions;
mod replay;
pub(super) use replay::ContextManager;
pub(super) mod responses;

use std::io::Read;
use std::sync::mpsc::Sender;

use crate::agent::message::{ChatMessage, NativeReplay};
use crate::agent::thinking::ThinkingLevel;
use crate::error::{Error, Result};
use crate::harness::{ModelMetadata, Protocol};

use super::ResponseEvent;
use crate::tools::ToolSchema;
use ahi_agent::ToolCall;

/// Hard cap on any serialized request, before the model's own declared limit.
pub(super) const REQUEST_CAP: u64 = 16 * 1024 * 1024;

/// How one model response ended.
#[derive(Debug, PartialEq)]
pub(super) enum StreamOutcome {
    Stopped,
    /// `text` is the assistant content streamed before the calls; `native`
    /// is what the continuation must replay verbatim (see `NativeReplay`).
    ToolCalls {
        text: String,
        calls: Vec<ToolCall>,
        native: Option<NativeReplay>,
    },
}

/// Everything a protocol needs to serialize one request.
pub(super) struct RequestContext<'a> {
    pub(super) model: &'a str,
    pub(super) thinking: ThinkingLevel,
    pub(super) metadata: &'a ModelMetadata,
    pub(super) messages: &'a [ChatMessage],
    /// Advertised builtin tools; `None` sends no tool field at all.
    pub(super) tools: Option<&'a [ToolSchema]>,
    /// A browser-login OpenAI credential: omit fields that endpoint rejects.
    pub(super) browser_token: bool,
    pub(super) sampling: Option<&'a super::profile::Sampling>,
    pub(super) instructions: &'a str,
}

impl<'a> RequestContext<'a> {
    pub(super) fn new(
        model: &'a str,
        thinking: ThinkingLevel,
        metadata: &'a ModelMetadata,
        messages: &'a [ChatMessage],
        tools: Option<&'a [ToolSchema]>,
        browser_token: bool,
    ) -> Self {
        Self {
            model,
            thinking,
            metadata,
            messages,
            tools,
            browser_token,
            sampling: None,
            instructions: crate::system_prompt::CORE,
        }
    }

    pub(super) fn with_instructions(mut self, instructions: &'a str) -> Self {
        self.instructions = instructions;
        self
    }

    /// Browser-login Responses rejects an output limit; otherwise honor the model's own.
    pub(super) fn output_budget(&self) -> Option<std::num::NonZeroU64> {
        self.metadata.max_tokens.filter(|_| !self.browser_token)
    }

    /// The reasoning effort to send, only when metadata explicitly permits it.
    pub(super) fn reasoning_effort(&self) -> Option<&'static str> {
        (self.metadata.reasoning == Some(true)
            && self.metadata.compat.supports_reasoning_effort == Some(true)
            && !matches!(
                self.thinking,
                ThinkingLevel::Default | ThinkingLevel::Off | ThinkingLevel::Max
            ))
        .then(|| self.thinking.as_str())
    }
}

/// Serialize a request and enforce the byte limits before any network use.
pub(super) fn request_body(protocol: Protocol, context: &RequestContext<'_>) -> Result<Vec<u8>> {
    super::profile::check_sampling(context.sampling, protocol)?;
    let value = match protocol {
        Protocol::OpenAiCompletions => chat_completions::request(context)?,
        Protocol::OpenAiResponses => responses::request(context),
        Protocol::AnthropicMessages => anthropic::request(context)?,
    };
    let body =
        serde_json::to_vec(&value).map_err(|_| Error::new("cannot serialize model request"))?;
    if body.len() as u64 > REQUEST_CAP {
        return Err(Error::limit(format!(
            "model request is {} bytes, over the 16 MiB request cap; /clear the conversation or send a shorter message",
            body.len()
        )));
    }
    if let Some(limit) = context
        .metadata
        .input_limits
        .max_request_bytes
        .filter(|limit| body.len() as u64 > limit.get())
    {
        return Err(Error::limit(format!(
            "model request is {} bytes, over inputLimits.maxRequestBytes ({limit}); /clear the conversation, send a shorter message, or select another model",
            body.len()
        )));
    }
    Ok(body)
}

/// Decode one streamed response into events and exactly one outcome.
pub(super) fn read_stream(
    protocol: Protocol,
    reader: impl Read + Send + 'static,
    sender: &Sender<ResponseEvent>,
    context: &RequestContext<'_>,
) -> Result<StreamOutcome> {
    let metadata = context.metadata;
    match protocol {
        Protocol::OpenAiCompletions => chat_completions::read_stream(reader, sender, metadata),
        Protocol::OpenAiResponses => responses::read_stream(reader, sender, context),
        Protocol::AnthropicMessages => anthropic::read_stream(reader, sender, metadata),
    }
}

/// A provider stopped this generation. Never promote its calls to a tool round.
fn output_limit(limit: Option<std::num::NonZeroU64>, saw_calls: bool) -> Error {
    let requested = limit
        .map(|n| format!(" (request limit: {n} tokens)"))
        .unwrap_or_default();
    let next = if saw_calls {
        "No tool calls from this reply ran. Ask for a fresh call with smaller arguments."
    } else {
        "Ask for a shorter answer, or quote the last complete point and ask the model to continue."
    };
    Error::limit(format!(
        "Reply cut short by the model's output limit{requested}. {next}"
    ))
}

/// Whether a `200` response must declare `text/event-stream` to be read.
/// Chat Completions gateways are held to it; the others validate framing.
pub(super) fn requires_event_stream_type(protocol: Protocol) -> bool {
    protocol == Protocol::OpenAiCompletions
}

pub(super) fn emit(sender: &Sender<ResponseEvent>, event: ResponseEvent) -> Result<()> {
    sender
        .send(event)
        .map_err(|_| Error::new("model response receiver closed"))
}

/// Reported usage, normalized: `input` includes cached tokens.
pub(super) fn usage_event(
    metadata: &ModelMetadata,
    input: u64,
    output: u64,
    cached: Option<u64>,
) -> ResponseEvent {
    ResponseEvent::Usage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        cost_usd: metadata.usage_cost(input, output, cached),
    }
}

#[cfg(test)]
mod differential_tests {
    use std::io::Cursor;
    use std::sync::mpsc;

    use serde_json::{json, Map, Value};

    use super::*;
    use crate::agent::message::{ToolPayload, TranscriptRole};

    fn canonical_transcript() -> Vec<ChatMessage> {
        let mut args = Map::new();
        args.insert("path".into(), json!("src/lib.rs"));
        let mut calls_msg = ChatMessage::new(TranscriptRole::Assistant, "Checking lib.rs.");
        calls_msg.tool = Some(ToolPayload::Calls {
            calls: vec![ToolCall {
                id: "call_diff_1".into(),
                name: "read_file".into(),
                arguments: args,
            }],
            native: None,
        });
        let mut result_msg = ChatMessage::new(TranscriptRole::Tool { exit_code: 0 }, "preview");
        result_msg.tool = Some(ToolPayload::Result {
            call_id: "call_diff_1".into(),
            name: "read_file".into(),
            content: "1 | pub mod cli;".into(),
        });
        vec![
            ChatMessage::new(TranscriptRole::Operator, "Inspect src/lib.rs"),
            calls_msg,
            result_msg,
        ]
    }

    fn text_fixture(protocol: Protocol) -> &'static str {
        match protocol {
            Protocol::OpenAiCompletions => concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello \"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
            Protocol::OpenAiResponses => concat!(
                "event: response.output_item.added\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"item_id\":\"msg_1\",\"delta\":\"hello \"}\n\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"item_id\":\"msg_1\",\"delta\":\"world\"}\n\n",
                "event: response.output_item.done\n",
                "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello world\"}]}}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello world\"}]}]}}\n\n",
            ),
            Protocol::AnthropicMessages => concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":10}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello \"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"world\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n",
            ),
        }
    }

    fn tool_call_fixture(protocol: Protocol) -> &'static str {
        match protocol {
            Protocol::OpenAiCompletions => concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_42\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
            Protocol::OpenAiResponses => concat!(
                "event: response.output_item.added\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_42\",\"name\":\"read_file\",\"arguments\":\"\",\"status\":\"in_progress\"}}\n\n",
                "event: response.function_call_arguments.delta\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\"}\n\n",
                "event: response.function_call_arguments.done\n",
                "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"item_id\":\"fc_1\",\"arguments\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\"}\n\n",
                "event: response.output_item.done\n",
                "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_42\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\",\"status\":\"completed\"}}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_42\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\",\"status\":\"completed\"}]}}\n\n",
            ),
            Protocol::AnthropicMessages => concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":10}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_42\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":4}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n",
            ),
        }
    }

    #[test]
    fn all_three_protocols_preserve_instructions_call_ids_and_results_in_requests() {
        let messages = canonical_transcript();
        let metadata = ModelMetadata {
            max_tokens: std::num::NonZeroU64::new(1024),
            ..ModelMetadata::default()
        };
        let context = RequestContext::new(
            "test-model",
            ThinkingLevel::Off,
            &metadata,
            &messages,
            None,
            false,
        );

        for protocol in Protocol::ALL {
            let bytes = request_body(protocol, &context).expect("valid request body");
            let json: Value = serde_json::from_slice(&bytes).expect("valid JSON");
            let serialized = json.to_string();
            assert!(
                serialized.contains("call_diff_1"),
                "{protocol:?} dropped call_id correlation"
            );
            assert!(
                serialized.contains("1 | pub mod cli;"),
                "{protocol:?} dropped tool result content"
            );
            assert!(
                serialized.contains("You are ahi"),
                "{protocol:?} dropped core system instructions"
            );
        }
    }

    #[test]
    fn all_three_protocols_decode_equivalent_text_and_tool_streams_identically() {
        let messages = canonical_transcript();
        let metadata = ModelMetadata {
            max_tokens: std::num::NonZeroU64::new(1024),
            ..ModelMetadata::default()
        };
        let context = RequestContext::new(
            "test-model",
            ThinkingLevel::Off,
            &metadata,
            &messages,
            None,
            false,
        );

        for protocol in Protocol::ALL {
            let (tx, rx) = mpsc::channel();
            let outcome = read_stream(
                protocol,
                Cursor::new(text_fixture(protocol).as_bytes().to_vec()),
                &tx,
                &context,
            )
            .unwrap_or_else(|err| panic!("{protocol:?} text stream failed: {err}"));
            assert_eq!(outcome, StreamOutcome::Stopped, "{protocol:?}");
            drop(tx);
            let combined: String = rx
                .into_iter()
                .filter_map(|event| match event {
                    ResponseEvent::TextDelta(delta) => Some(delta),
                    _ => None,
                })
                .collect();
            assert_eq!(combined, "hello world", "{protocol:?}");

            let (tx, _rx) = mpsc::channel();
            let outcome = read_stream(
                protocol,
                Cursor::new(tool_call_fixture(protocol).as_bytes().to_vec()),
                &tx,
                &context,
            )
            .unwrap_or_else(|err| panic!("{protocol:?} tool stream failed: {err}"));
            let StreamOutcome::ToolCalls { calls, .. } = outcome else {
                panic!("{protocol:?} expected ToolCalls outcome, got {outcome:?}");
            };
            assert_eq!(calls.len(), 1, "{protocol:?}");
            assert_eq!(calls[0].id, "call_42", "{protocol:?}");
            assert_eq!(calls[0].name, "read_file", "{protocol:?}");
            assert_eq!(calls[0].arguments["path"], "src/lib.rs", "{protocol:?}");
        }
    }
}
