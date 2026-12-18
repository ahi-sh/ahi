//! Turn-local provider view. The durable recorder owns the original exchanges.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::{ChatMessage, Exchanges, Fold, ToolPayload, FOLD_TRIGGER_BYTES};
use crate::error::{Error, Result};
use crate::harness::ModelMetadata;

type Plan = HashMap<usize, String>;

pub(in crate::agent::backend) struct ContextManager {
    messages: Vec<ChatMessage>,
    hints: HashMap<usize, usize>,
    budget: usize,
    pending: Option<Receiver<Plan>>,
    planned_through: usize,
}

impl ContextManager {
    pub(in crate::agent::backend) fn new(
        messages: Vec<ChatMessage>,
        metadata: &ModelMetadata,
    ) -> Self {
        let budget = metadata
            .input_limits
            .max_request_bytes
            .map_or(FOLD_TRIGGER_BYTES, |n| {
                n.get().min(FOLD_TRIGGER_BYTES as u64) as usize
            });
        Self {
            messages,
            hints: HashMap::new(),
            budget,
            pending: None,
            planned_through: 0,
        }
    }

    // Only explicit preloads may edit the transcript outside the append path.
    pub(in crate::agent::backend) fn preload(&mut self) -> &mut Vec<ChatMessage> {
        self.invalidate();
        self.hints.clear();
        &mut self.messages
    }

    fn invalidate(&mut self) {
        self.pending = None;
        self.planned_through = 0;
    }

    pub(in crate::agent::backend) fn append(
        &mut self,
        assistant: ChatMessage,
        results: Vec<ChatMessage>,
        hint: Option<usize>,
    ) {
        self.messages.push(assistant);
        self.messages.extend(results);
        if let Some(length) = hint {
            self.hints.insert(self.messages.len() - 1, length);
        }
    }

    fn inject(&mut self, plan: Plan) -> bool {
        let mut changed = false;
        for (index, mut replacement) in plan {
            if let Some(ToolPayload::Result { content, .. }) = &mut self.messages[index].tool {
                let length = self.hints.get(&index).copied().unwrap_or(content.len());
                if replacement.len() < length {
                    if let Some(start) = self.hints.get_mut(&index) {
                        *start = replacement.len();
                        replacement.push_str(&content[length..]);
                    }
                    *content = replacement;
                    changed = true;
                }
            }
        }
        changed
    }

    fn prepare(&mut self) {
        // Only the matching inputs are needed. Never clone presentation data,
        // native reasoning, instructions or unrelated conversation text.
        let mut bytes = 0usize;
        let mut snapshot = Vec::with_capacity(self.messages.len());
        for message in &self.messages {
            let mut item = ChatMessage::new(message.role, "");
            item.tool = match &message.tool {
                Some(ToolPayload::Calls { calls, .. }) => Some(ToolPayload::Calls {
                    calls: calls.clone(),
                    native: None,
                }),
                Some(ToolPayload::Result { content, .. }) => {
                    bytes = bytes.saturating_add(content.len());
                    if bytes > self.budget {
                        return;
                    }
                    message.tool.clone()
                }
                None => None,
            };
            snapshot.push(item);
        }
        let hints = self.hints.clone();
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("ahi-context".into())
            .spawn(move || {
                let plan = Exchanges::plan(&snapshot, Fold::Duplicates, &hints);
                let _ = tx.send(plan.folded);
            })
            .is_ok()
        {
            self.pending = Some(rx);
        }
    }

    pub(in crate::agent::backend) fn view(
        &mut self,
        cancel: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Result<&[ChatMessage]> {
        let mut bytes = Exchanges::of(&self.messages).paired_bytes;
        if let Some(job) = self.pending.take() {
            let plan = loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Error::new("response cancelled"));
                }
                if deadline.is_some_and(|end| Instant::now() >= end) {
                    return Err(Error::new(
                        "turn deadline reached during context preparation",
                    ));
                }
                let wait = if bytes >= self.budget {
                    Duration::from_millis(5)
                } else {
                    Duration::ZERO
                };
                match job.recv_timeout(wait) {
                    Ok(plan) => break Some(plan),
                    Err(RecvTimeoutError::Disconnected) => break None,
                    Err(RecvTimeoutError::Timeout) if wait.is_zero() => {
                        self.pending = Some(job);
                        break None;
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                }
            };
            if plan.is_some_and(|p| self.inject(p)) {
                bytes = Exchanges::of(&self.messages).paired_bytes;
            }
        }

        if self.pending.is_none() && self.planned_through != self.messages.len() {
            self.planned_through = self.messages.len();
            if bytes >= self.budget {
                // One batch can jump over both thresholds. Include any tail
                // appended while the previous snapshot was being prepared.
                let mode = if bytes > FOLD_TRIGGER_BYTES {
                    Fold::Superseded
                } else {
                    Fold::Duplicates
                };
                let plan = Exchanges::plan(&self.messages, mode, &self.hints);
                self.inject(plan.folded);
            } else if bytes >= (self.budget * 7).div_ceil(10) {
                self.prepare();
            }
        }
        Ok(&self.messages)
    }

    /// Only called after serialization fails before transmission. Every retry
    /// removes bytes, so a request with irreducible evidence still fails closed.
    pub(in crate::agent::backend) fn shrink(&mut self) -> bool {
        self.invalidate();
        let latest = self.messages.len().checked_sub(1);
        let newest = latest.filter(|index| self.hints.contains_key(index));
        if !self.hints.is_empty() {
            self.hints.retain(|&index, length| {
                if newest.is_some_and(|i| i != index) {
                    return true;
                }
                if let Some(ToolPayload::Result { content, .. }) = &mut self.messages[index].tool {
                    content.truncate(*length);
                }
                false
            });
            return true;
        }
        let plan = Exchanges::plan(&self.messages, Fold::Duplicates, &self.hints);
        self.inject(plan.folded)
    }
}

#[cfg(test)]
#[path = "prepared_view.rs"]
mod prepared_view;
