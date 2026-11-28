use std::collections::BTreeMap;
use std::io::Read;
use std::num::NonZeroU16;
use std::path::Path;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::precommit::policy::valid_rule_id;

pub(crate) type Targets = BTreeMap<String, Target>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Destination {
    pub(crate) name: String,
    pub(crate) endpoint: Target,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    host: String,
    user: String,
    #[serde(default = "default_port")]
    port: NonZeroU16,
    directory: String,
}

fn default_port() -> NonZeroU16 {
    NonZeroU16::new(22).unwrap()
}

pub(crate) fn load(config: &Path, names: &[String]) -> Result<Targets> {
    if names.is_empty() {
        return Ok(Targets::new());
    }
    let path = config.join("ssh-targets.json");
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Targets::new()),
        Err(error) => {
            return Err(Error::policy(format!(
                "cannot open {}: {error}",
                path.display()
            )))
        }
    };
    let mut data = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|error| Error::policy(format!("cannot read {}: {error}", path.display())))?;
    if data.len() > 1024 * 1024 {
        return Err(Error::policy("ssh-targets.json exceeds 1 MiB"));
    }
    let mut input = serde_json::Deserializer::from_slice(&data);
    let mut targets = serde::Deserializer::deserialize_map(&mut input, TargetMap)
        .and_then(|targets| input.end().map(|()| targets))
        .map_err(|error| Error::policy(format!("invalid ssh-targets.json: {error}")))?;
    targets.retain(|name, _| names.contains(name));
    Ok(targets)
}

struct TargetMap;

impl<'de> serde::de::Visitor<'de> for TargetMap {
    type Value = Targets;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a map of saved SSH targets")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Targets, A::Error> {
        use serde::de::Error;
        let mut targets = Targets::new();
        while let Some((name, target)) = map.next_entry::<String, Target>()? {
            if !valid_rule_id(&name) || !target.valid() {
                return Err(A::Error::custom(
                    "invalid target name, host, user or absolute checkout directory",
                ));
            }
            if targets.insert(name, target).is_some() {
                return Err(A::Error::custom("duplicate SSH target name"));
            }
        }
        Ok(targets)
    }
}

fn identifier(value: &str) -> bool {
    value.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

impl Target {
    fn valid(&self) -> bool {
        (identifier(&self.host) || self.host.parse::<std::net::Ipv6Addr>().is_ok())
            && identifier(&self.user)
            && self.directory.starts_with('/')
            && crate::tool_policy::normalize_relative_path(self.directory.trim_start_matches('/'))
                .is_some()
            && !self
                .directory
                .split('/')
                .any(|part| matches!(part, "." | ".."))
    }

    pub(super) fn directory(&self, relative: &str) -> String {
        if relative.is_empty() {
            self.directory.clone()
        } else {
            format!("{}/{relative}", self.directory.trim_end_matches('/'))
        }
    }

    pub(crate) fn location(&self, relative: &str) -> String {
        format!(
            "{}@{} port {} in {}",
            self.user,
            self.host,
            self.port,
            self.directory(relative)
        )
    }

    pub(super) fn command(
        &self,
        executable: &Path,
        relative: &str,
        argv: &[String],
    ) -> Vec<String> {
        // OpenSSH sends one remote command string. The account's POSIX shell removes
        // one layer of quoting for the directory and each argument, including empty ones.
        let directory = self.directory(relative);
        let directory = shlex::try_quote(&directory).expect("validated SSH directory");
        let words = shlex::try_join(argv.iter().map(String::as_str)).expect("validated SSH argv");
        let remote = format!("cd {directory} && exec {words}");
        let mut transport = vec![executable.to_string_lossy().into_owned()];
        transport.extend(
            [
                "-T",
                "-a",
                "-x",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "PermitLocalCommand=no",
                "-p",
            ]
            .map(str::to_owned),
        );
        transport.extend([
            self.port.to_string(),
            "-l".into(),
            self.user.clone(),
            "--".into(),
            self.host.clone(),
            remote,
        ]);
        transport
    }
}
