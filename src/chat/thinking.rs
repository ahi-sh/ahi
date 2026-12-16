//! Thinking level adapter for the chat screen. Core state lives in
//! `crate::agent::thinking`.

use super::backend::Selection;
pub(crate) use crate::agent::thinking::{write, ThinkingLevel};
use crate::directories::Directories;
use crate::harness::{chat_effort_profile, ReasoningEffort};

#[derive(Default)]
pub(crate) struct Choices(Option<ReasoningEffort>);

impl Choices {
    pub(super) fn load(state: &Directories, selection: &Selection) -> Self {
        Self(chat_effort_profile(
            state,
            &selection.gateway,
            &selection.model,
        ))
    }

    pub(super) fn preference(
        &self,
        state: &Directories,
        selection: &Selection,
    ) -> (ThinkingLevel, Option<String>) {
        crate::agent::thinking::read(state, selection, crate::agent::Origin::Tui, |level| {
            self.accepts(level)
        })
    }

    fn effective<'a>(&'a self, level: &'a str) -> Option<&'a str> {
        crate::agent::thinking::resolve(self.0.as_ref(), level).map(display_level)
    }

    pub(crate) fn visible(&self, level: &str) -> bool {
        self.effective(level) == Some(level)
    }

    pub(crate) fn default_level(&self) -> Option<&str> {
        self.0
            .as_ref()
            .map(|profile| display_level(&profile.default))
    }

    pub(super) fn accepts(&self, level: ThinkingLevel) -> bool {
        self.effective(level.as_str()).is_some()
    }

    pub(super) fn next(&self, current: ThinkingLevel) -> ThinkingLevel {
        let mut level = self
            .effective(current.as_str())
            .and_then(ThinkingLevel::parse)
            .unwrap_or(current);
        loop {
            level = level.next();
            if self.visible(level.as_str()) {
                return level;
            }
        }
    }

    pub(super) fn label(&self, level: ThinkingLevel) -> String {
        let requested = level.as_str();
        if let (ThinkingLevel::Default, Some(default)) = (level, self.default_level()) {
            return format!("default ({default})");
        }
        match self.effective(requested) {
            None => format!("{requested} (unsupported)"),
            Some(value) if value != requested => format!("{requested} ({value})"),
            _ => requested.to_owned(),
        }
    }
}

fn display_level(wire: &str) -> &str {
    if wire == "none" {
        "off"
    } else {
        wire
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::directories::Directories;

    #[test]
    fn thinking_level_is_persisted_and_an_invalid_file_falls_back() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-thinking");
        fs::write(state.join("thinking"), "high\n").unwrap();
        let screen =
            super::super::ChatScreen::load(&Directories::single_root(&state), "openai/gpt-4.1");
        assert_eq!(screen.thinking(), ThinkingLevel::High);

        fs::write(state.join("thinking"), "loud\n").unwrap();
        let screen =
            super::super::ChatScreen::load(&Directories::single_root(&state), "openai/gpt-4.1");
        assert_eq!(screen.thinking(), ThinkingLevel::Default);
        assert!(screen
            .messages()
            .iter()
            .any(|message| message.text == "unknown thinking level; using default"));
        assert_eq!(
            fs::read_to_string(state.join("thinking")).unwrap().trim(),
            "loud"
        );
        let _ = fs::remove_dir_all(state);
    }
}
