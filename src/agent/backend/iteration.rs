//! One turn of model generation, policy checks and ordered tool exchanges.

mod retrieval;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

use super::protocol::{self, StreamOutcome};
use super::tool_loop::{ToolRuntime, TurnContext};
use super::ResponseEvent;
use crate::agent::message::{ChatMessage, ToolPayload, TranscriptRole};
use crate::directories::Directories;
use crate::error::{Error, Result};
use crate::tool_policy::grants::SessionGrants;
use crate::tools::ToolSchema;

pub(super) struct Turn<'a> {
    pub state: &'a Directories,
    pub workspace: Option<&'a Path>,
    pub actions: Option<&'a Path>,
    pub grants: SessionGrants,
    pub context: TurnContext,
}

pub(super) struct ModelInput<'a> {
    pub messages: &'a [ChatMessage],
    pub schemas: Option<&'a [ToolSchema]>,
    pub sampling: Option<&'a super::profile::Sampling>,
    pub instructions: &'a str,
}

pub(super) enum Generation {
    /// Only a size rejection before transmission can retry with shorter instructions.
    RequestTooLarge(Error),
    Response(StreamOutcome),
}

pub(super) fn cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::new("response cancelled"))
    } else {
        Ok(())
    }
}

impl Turn<'_> {
    pub fn run(
        self,
        selection: &super::Selection,
        destination: &str,
        skills: Vec<String>,
        mut messages: Vec<ChatMessage>,
        sender: &Sender<ResponseEvent>,
        mut generate: impl FnMut(ModelInput<'_>) -> Result<Generation>,
    ) -> Result<()> {
        let directory = self
            .workspace
            .ok_or_else(|| Error::policy("cannot resolve the instruction working directory"))?
            .canonicalize()
            .map_err(|_| Error::policy("cannot resolve the instruction working directory"))?;
        #[cfg(not(test))]
        let operator_home = std::env::home_dir();
        #[cfg(test)]
        let operator_home = Some(self.state.state.join("operator-home"));
        let paths =
            crate::system_prompt::DiscoveryPaths::discover(&directory, operator_home.as_deref())?;
        let instruction_files = crate::system_prompt::Instructions::load(&paths)?;
        let child = self.context.caller.origin == crate::agent::Origin::Delegate;
        let deadline = self.context.deadline;
        let mode = self.context.mode.clone();
        let cancel = Arc::clone(&self.context.cancel);
        let profile = super::profile::Profile::load(
            &self.state.config,
            selection,
            self.context.caller.origin,
            mode.label(),
            self.context.task.as_deref(),
        )?;
        let preload_reads = !self.context.reads.is_empty();
        let mut tools = ToolRuntime::load(
            &paths,
            self.state,
            &selection.gateway,
            destination,
            self.grants,
            self.actions,
            self.context,
        )?;
        if !skills.is_empty() {
            cancelled(&cancel)?;
            let runtime = tools.as_mut().ok_or_else(|| Error::policy(
                "explicit skill loading is disabled: no installed skill is approved by the active tool policy"
            ))?;
            runtime.load_explicit(skills, &mut messages, sender)?;
        }
        if preload_reads {
            cancelled(&cancel)?;
            tools
                .as_mut()
                .ok_or_else(|| Error::policy("explicit reads require an active tool policy"))?
                .load_reads(&mut messages, sender)?;
        }
        let (schemas, policy_details) = tools.as_ref().map(ToolRuntime::model_capabilities).unzip();
        let names: Vec<_> = schemas.iter().flatten().map(|schema| schema.name).collect();
        let mut instructions =
            instruction_files.for_turn(mode.label(), &directory, &names, &profile.guidance());
        let policy_start = instructions.len();
        instructions.push_str(policy_details.as_deref().unwrap_or_default());
        let mut can_omit_policy = instructions.len() > policy_start;
        let mut tool_rounds = 0usize;
        let mut history = retrieval::History::default();
        let mut advisories = Vec::new();
        loop {
            cancelled(&cancel)?;
            if child && deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(Error::new("assignment deadline reached"));
            }
            let outcome = generate(ModelInput {
                messages: &messages,
                schemas: schemas.as_deref(),
                instructions: &instructions,
                sampling: profile.sampling.as_ref(),
            })?;
            if matches!(outcome, Generation::RequestTooLarge(_)) && !advisories.is_empty() {
                // Prefer dropping an unsent hint. If older hints alone overflow
                // the request, remove them together before rejecting evidence.
                let first = if advisories
                    .last()
                    .is_some_and(|&(end, _)| end == messages.len())
                {
                    advisories.len() - 1
                } else {
                    0
                };
                for (end, length) in advisories.drain(first..) {
                    if let Some(content) = retrieval::last_result(&mut messages[..end]) {
                        content.truncate(length);
                    }
                }
                continue;
            }
            let (text, calls, native) = match outcome {
                Generation::RequestTooLarge(_) if tool_rounds == 0 && can_omit_policy => {
                    instructions.replace_range(policy_start.., "\n\nPolicy rules omitted to fit the request limit. Every tool call still requires authorization.");
                    can_omit_policy = false;
                    continue;
                }
                Generation::RequestTooLarge(error) => return Err(error),
                Generation::Response(StreamOutcome::Stopped) => return Ok(()),
                Generation::Response(StreamOutcome::ToolCalls {
                    text,
                    calls,
                    native,
                }) => (text, calls, native),
            };
            protocol::emit(
                sender,
                ResponseEvent::ToolCallsRequested {
                    calls: calls.clone(),
                    native: native.clone(),
                },
            )?;
            let Some(tools) = tools.as_mut() else {
                return Err(Error::policy(match self.actions {
                    Some(path) => format!(
                        "tool execution is disabled: no rule in {} approves a builtin tool",
                        path.display()
                    ),
                    None => format!(
                        "tool execution is disabled: no {} rule approves a builtin tool in this working directory",
                        crate::tool_policy::FILE_NAME
                    ),
                }));
            };
            cancelled(&cancel)?;
            tool_rounds += 1;
            if child && tool_rounds > 64 {
                return Err(Error::policy(
                    "scratch child exceeded 64 tool rounds in one turn",
                ));
            }
            let mut results = tools.run_round(&calls, sender)?;
            let advisory = history.annotate(&calls, &mut results);
            let mut assistant = ChatMessage::new(TranscriptRole::Assistant, text);
            assistant.tool = Some(ToolPayload::Calls { calls, native });
            messages.push(assistant);
            messages.extend(results);
            if let Some(length) = advisory {
                advisories.push((messages.len(), length));
            }
        }
    }
}
