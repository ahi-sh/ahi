//! Thinking level and the `<state>/thinking` file.

use std::fs;

use crate::directories::Directories;
use crate::error::{Error, Result};

/// Reasoning display level stored in `<state>/thinking`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
}

impl ThinkingLevel {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    pub(crate) fn next(self) -> Self {
        match self {
            Self::Off => Self::Minimal,
            Self::Minimal => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Off,
        }
    }
}

/// Read the stored level. A missing file is `medium` with no notice.
pub(crate) fn read(state_dir: &Directories) -> (ThinkingLevel, Option<String>) {
    let path = state_dir.state.join("thinking");
    if !path.exists() {
        return (ThinkingLevel::Medium, None);
    }
    match fs::read_to_string(&path) {
        Ok(text) => match ThinkingLevel::parse(text.trim()) {
            Some(level) => (level, None),
            None => (
                ThinkingLevel::Medium,
                Some("unknown thinking level; using medium".to_string()),
            ),
        },
        Err(_) => (
            ThinkingLevel::Medium,
            Some("thinking level unreadable; using medium".to_string()),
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
