//! Thinking level adapter for the chat screen. Core state lives in
//! `crate::agent::thinking`.

pub(crate) use crate::agent::thinking::{read, write, ThinkingLevel};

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
