//! Turn-local evidence for advisory feedback. Never used to authorize or skip a call.

use std::collections::HashSet;
use std::hash::BuildHasher;

use crate::agent::message::{ChatMessage, ToolPayload, TranscriptRole};
use crate::tools::{self, ToolCall};

const ADVISORY: &str = "\n[Repeated retrieval: this round returned previously seen evidence. If it covers the request, answer now. Otherwise target the unresolved gap.]";
const HISTORY_SIZE: usize = 32_768;

#[derive(Default)]
pub(super) struct History {
    seen: HashSet<u64>,
}

pub(super) fn last_result(messages: &mut [ChatMessage]) -> Option<&mut String> {
    match messages.last_mut()?.tool.as_mut()? {
        ToolPayload::Result { content, .. } => Some(content),
        _ => None,
    }
}

impl History {
    /// The recorder already has the original bytes. Keep notes in the provider view for this turn.
    pub(super) fn annotate(
        &mut self,
        calls: &[ToolCall],
        results: &mut [ChatMessage],
    ) -> Option<usize> {
        let mut repeated = true;
        for (call, result) in calls.iter().zip(results.iter()) {
            let Some(ToolPayload::Result { content, .. }) = &result.tool else {
                self.seen.clear();
                return None;
            };
            if !matches!(result.role, TranscriptRole::Tool { exit_code: 0 })
                || !matches!(
                    call.name.as_str(),
                    tools::READ_FILE | tools::SEARCH_FILES | tools::LIST_DIR | tools::FIND_FILES
                )
            {
                self.seen.clear();
                return None;
            }
            repeated &= self.observe(call, content);
        }
        if !repeated {
            return None;
        }
        let content = last_result(results)?;
        let length = content.len();
        if length + ADVISORY.len() > 64 * 1024 {
            return None;
        }
        content.push_str(ADVISORY);
        Some(length)
    }

    fn remember(&mut self, item: impl std::hash::Hash) -> bool {
        if self.seen.len() >= HISTORY_SIZE {
            self.seen.clear();
        }
        !self.seen.insert(self.seen.hasher().hash_one(item))
    }

    fn observe(&mut self, call: &ToolCall, content: &str) -> bool {
        if call.name == tools::SEARCH_FILES && call.arguments.contains_key("extract") {
            // A projected substring is not evidence for the whole source line.
            let args = serde_json::to_vec(&call.arguments).expect("JSON arguments serialize");
            return self.remember((&call.name, args, content));
        }
        let path = call
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".");
        let mut rows = 0;
        let mut repeated = true;
        for line in content.lines() {
            let row = match call.name.as_str() {
                tools::READ_FILE => line.split_once(" | ").and_then(|(number, text)| {
                    Some((path, number.trim().parse::<usize>().ok()?, text))
                }),
                tools::SEARCH_FILES if line == "--" => continue,
                tools::SEARCH_FILES => search_row(line),
                _ => None,
            };
            if let Some(row) = row {
                rows += 1;
                repeated &= self.remember(row);
            } else if call.name != tools::READ_FILE || !line.starts_with("[lines ") {
                // Listings, empty searches and ambiguous framing require an exact repeat.
                let args = serde_json::to_vec(&call.arguments).expect("JSON arguments serialize");
                return self.remember((&call.name, args, content));
            }
        }
        rows > 0 && repeated
    }
}

fn search_row(line: &str) -> Option<(&str, usize, &str)> {
    if line.starts_with('"') {
        return None;
    }
    let (path, rest) = line.split_once(':')?;
    let (number, text) = rest.split_once([':', '-'])?;
    Some((path, number.parse().ok()?, text))
}
