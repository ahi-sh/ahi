use super::Skill;
#[cfg(unix)]
use super::{files, no_link_chain, valid_script};
#[cfg(unix)]
use std::{fs, io::Read};

#[cfg(unix)]
pub(crate) fn runnable_scripts(skill: &Skill) -> Vec<String> {
    if !skill
        .dir
        .parent()
        .is_some_and(|root| no_link_chain(root) == Ok(true))
        || no_link_chain(&skill.dir.join("scripts")) != Ok(true)
    {
        return Vec::new();
    }
    let mut scripts = Vec::new();
    let mut directories = vec![String::from("scripts")];
    while let Some(relative) = directories.pop() {
        let Ok(entries) = fs::read_dir(skill.dir.join(&relative)) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let child = format!("{relative}/{name}");
            if !valid_script(&child) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                directories.push(child);
            } else if kind.is_file() && executable_program(skill, &child).is_ok() {
                scripts.push(child);
            }
        }
    }
    scripts.sort_unstable();
    scripts
}

#[cfg(unix)]
fn executable_program(skill: &Skill, script: &str) -> Result<String, &'static str> {
    use rustix::fs::{accessat, Access, AtFlags, CWD};

    let path = skill.dir.join(script);
    let (mut file, _) = files::open(&skill.dir, script)
        .map_err(|_| "the skill script is not a regular, non-symlink file or cannot be read")?;
    accessat(CWD, &path, Access::EXEC_OK, AtFlags::EACCESS)
        .map_err(|_| "the skill script is not executable")?;
    let mut marker = [0; 2];
    if file.read_exact(&mut marker).is_err() || marker != *b"#!" {
        return Err("a skill script must start with a shebang");
    }
    path.into_os_string()
        .into_string()
        .map_err(|_| "skill script path is not UTF-8")
}

#[cfg(unix)]
pub(crate) fn script_program(skill: &Skill, script: &str) -> Result<String, &'static str> {
    if !valid_script(script) {
        return Err("script must be a relative file below scripts/");
    }
    if !skill
        .dir
        .parent()
        .is_some_and(|root| no_link_chain(root) == Ok(true))
    {
        return Err("the skill root is not a real directory");
    }
    executable_program(skill, script)
}

#[cfg(not(unix))]
pub(crate) fn runnable_scripts(_: &Skill) -> Vec<String> {
    Vec::new()
}

#[cfg(not(unix))]
pub(crate) fn script_program(_: &Skill, _: &str) -> Result<String, &'static str> {
    Err("skill-relative script execution currently requires Unix")
}
