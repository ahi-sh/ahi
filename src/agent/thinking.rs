//! Operator preferences are scoped to a gateway and model. Recorded sessions
//! keep their own selection independently of later preference changes.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};

pub(crate) use ahi_agent::ThinkingLevel;
use ahi_agent::{Origin, Selection};

use crate::directories::{create_private_dir, private_file, Directories};
use crate::error::{Error, Result};
use crate::harness::{chat_effort_profile, ReasoningEffort};

type Preferences = BTreeMap<String, String>;

fn key(selection: &Selection) -> String {
    format!("{}/{}", selection.gateway, selection.model)
}

fn preferences(state: &Directories) -> io::Result<Option<Preferences>> {
    match fs::read(state.state.join("thinking.json")) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn resolve<'a>(profile: Option<&'a ReasoningEffort>, level: &'a str) -> Option<&'a str> {
    match (profile, level) {
        (_, "default") => Some("default"),
        (None, "max") => None,
        (None, _) => Some(level),
        (Some(profile), _) => profile.resolve(level),
    }
}

pub(crate) fn exec_preference(
    state: &Directories,
    selection: &Selection,
) -> (ThinkingLevel, Option<String>) {
    read(state, selection, Origin::Exec, |level| {
        let profile = chat_effort_profile(state, &selection.gateway, &selection.model);
        resolve(profile.as_ref(), level.as_str()).is_some()
    })
}

pub(crate) fn read(
    state: &Directories,
    selection: &Selection,
    origin: Origin,
    accepts: impl FnOnce(ThinkingLevel) -> bool,
) -> (ThinkingLevel, Option<String>) {
    let value = match preferences(state) {
        Ok(Some(mut entries)) => entries.remove(&key(selection)),
        Ok(None) if origin == Origin::Tui => match fs::read_to_string(state.state.join("thinking"))
        {
            Ok(value) => Some(value),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return fallback("thinking level unreadable"),
        },
        Ok(None) => None,
        Err(_) => return fallback("thinking.json unreadable"),
    };
    let Some(value) = value else {
        return (ThinkingLevel::Default, None);
    };
    let Some(level) = ThinkingLevel::parse(value.trim()) else {
        return fallback("unknown thinking level");
    };
    if level != ThinkingLevel::Default && !accepts(level) {
        return fallback(&format!(
            "saved thinking level {} unsupported",
            level.as_str()
        ));
    }
    (level, None)
}

fn fallback(problem: &str) -> (ThinkingLevel, Option<String>) {
    (
        ThinkingLevel::Default,
        Some(format!("{problem}; using default")),
    )
}

pub(crate) fn write(
    state: &Directories,
    selection: &Selection,
    level: ThinkingLevel,
) -> Result<()> {
    let path = state.state.join("thinking.json");
    let temporary = state.state.join("thinking.json.tmp");
    create_private_dir(&state.state)
        .map_err(|error| Error::new(format!("cannot create {}: {error}", state.state.display())))?;
    // Take the exclusive save slot before reading other models' preferences.
    let mut file = private_file()
        .create_new(true)
        .open(&temporary)
        .map_err(|error| Error::new(format!("cannot create {}: {error}", temporary.display())))?;
    let result = (|| -> io::Result<()> {
        let mut entries = preferences(state)?.unwrap_or_default();
        entries.insert(key(selection), level.as_str().to_owned());
        serde_json::to_writer_pretty(&mut file, &entries)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(temporary);
        return Err(Error::new(format!(
            "cannot save {}: {error}",
            path.display()
        )));
    }
    Ok(())
}
