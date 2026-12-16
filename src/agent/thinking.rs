//! Thinking level persistence in `<state>/thinking`.
//! The `ThinkingLevel` enum itself lives in `ahi-agent`.

use std::fs;

pub(crate) use ahi_agent::ThinkingLevel;

use crate::directories::Directories;
use crate::error::{Error, Result};

/// Read the stored level. A missing file is `default` with no notice.
pub(crate) fn read(state_dir: &Directories) -> (ThinkingLevel, Option<String>) {
    let path = state_dir.state.join("thinking");
    if !path.exists() {
        return (ThinkingLevel::Default, None);
    }
    match fs::read_to_string(&path) {
        Ok(text) => match ThinkingLevel::parse(text.trim()) {
            Some(level) => (level, None),
            None => (
                ThinkingLevel::Default,
                Some("unknown thinking level; using default".to_string()),
            ),
        },
        Err(_) => (
            ThinkingLevel::Default,
            Some("thinking level unreadable; using default".to_string()),
        ),
    }
}

/// Write the level as a single line. An invalid file is left unchanged.
pub(crate) fn write(state_dir: &Directories, level: ThinkingLevel) -> Result<()> {
    let path = state_dir.state.join("thinking");
    crate::directories::create_private_dir(&state_dir.state).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            state_dir.state.display()
        ))
    })?;
    let level = level.as_str();
    crate::directories::write_private(&path, format!("{level}\n").as_bytes())
        .map_err(|err| Error::new(format!("failed to write {}: {err}", path.display())))
}
