use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use serde::Deserialize;
use serde_json::Value;

use super::diagnostics::{self, Capture, Request};
use super::helpers::{analysis_program, Workspace};
use super::run_command::{self, CommandOutput, CommandReport, CommandUpdate};
use super::ssh_target::Destination;
use super::{PreparedCall, ToolFailure};

const INVALID: &str = "invalid remote diagnostic response; remote command outcome unconfirmed";
const SOURCE_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteDirectory {
    host: String,
    cwd: String,
    checkout: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    status: i32,
    fingerprints: BTreeMap<String, String>,
}

struct Stream {
    log: Option<File>,
    window: diagnostics::OutputWindow,
}

impl Stream {
    fn new(log: Option<File>) -> Self {
        Self {
            log,
            window: diagnostics::OutputWindow::default(),
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        if let Some(log) = &mut self.log {
            log.write_all(bytes)
                .map_err(|_| "cannot retain remote command output")?;
        }
        self.window.push(bytes);
        Ok(())
    }
}

enum Response {
    Completed(RemoteDirectory, Completion, CommandOutput),
    Refused(&'static str),
}

fn receive(
    mut input: impl Read,
    stdout: Option<File>,
    stderr: Option<File>,
) -> Result<Response, &'static str> {
    let mut out = Stream::new(stdout);
    let mut err = Stream::new(stderr);
    let mut start = None;
    let mut finish: Option<Completion> = None;
    let mut refused = None;
    let mut data = Vec::new();
    let mut kind = [0];
    while input.read(&mut kind).map_err(|_| INVALID)? != 0 {
        let mut size = [0; 4];
        input.read_exact(&mut size).map_err(|_| INVALID)?;
        let size = u32::from_be_bytes(size) as usize;
        if size > 64 * 1024 || finish.is_some() || refused.is_some() {
            return Err(INVALID);
        }
        data.resize(size, 0);
        input.read_exact(&mut data).map_err(|_| INVALID)?;
        match kind[0] {
            b'B' if start.is_none() => {
                let directory: RemoteDirectory =
                    serde_json::from_slice(&data).map_err(|_| INVALID)?;
                if directory.host.is_empty()
                    || !directory.cwd.starts_with('/')
                    || !directory.checkout.starts_with('/')
                {
                    return Err(INVALID);
                }
                start = Some(directory);
            }
            b'O' if start.is_some() => out.append(&data)?,
            b'E' if start.is_some() => err.append(&data)?,
            b'F' if start.is_some() => {
                finish = Some(serde_json::from_slice(&data).map_err(|_| INVALID)?)
            }
            b'X' if start.is_none() => {
                let reason: String = serde_json::from_slice(&data).map_err(|_| INVALID)?;
                refused = Some(match reason.as_str() {
                    "cannot enter the configured remote working directory" => {
                        "cannot enter the configured remote working directory"
                    }
                    "could not start the approved remote command" => {
                        "could not start the approved remote command"
                    }
                    _ => return Err(INVALID),
                });
            }
            _ => return Err(INVALID),
        }
    }
    if let Some(message) = refused {
        Ok(Response::Refused(message))
    } else {
        let (out_bytes, stdout_cut) = out.window.finish();
        let (err_bytes, stderr_cut) = err.window.finish();
        Ok(Response::Completed(
            start.ok_or(INVALID)?,
            finish.ok_or(INVALID)?,
            CommandOutput {
                stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
                stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
                stdout_cut,
                stderr_cut,
            },
        ))
    }
}

fn source_name(directory: &RemoteDirectory, path: &str) -> Option<String> {
    let absolute = if path.starts_with('/') {
        path.into()
    } else {
        format!("{}/{path}", directory.cwd)
    };
    let mut parts = Vec::new();
    for part in absolute.split('/') {
        match part {
            "" | "." => (),
            ".." => return None,
            _ => parts.push(part),
        }
    }
    let path = format!("/{}", parts.join("/"));
    path.strip_prefix(directory.checkout.trim_end_matches('/'))?
        .strip_prefix('/')
        .map(str::to_owned)
}

fn verified_source(workspace: &Workspace, name: &str, expected: &str) -> bool {
    let Ok(file) = workspace.open_read(name) else {
        return false;
    };
    if file.size > SOURCE_LIMIT {
        return false;
    }
    let mut bytes = Vec::new();
    file.file
        .take(SOURCE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes.len() as u64 <= SOURCE_LIMIT
        && crate::session::sha256_hex(&bytes) == expected
}

fn attach_sources(
    report: &mut Value,
    workspace: &Workspace,
    directory: &RemoteDirectory,
    files: &[String],
    fingerprints: &BTreeMap<String, String>,
) {
    let Some(items) = report["diagnostics"].as_array_mut() else {
        return;
    };
    let mut verified = BTreeMap::new();
    let mut attach = |location: &mut Value| {
        let Some(path) = location["path"].as_str() else {
            return;
        };
        let Some(name) = source_name(directory, path) else {
            return;
        };
        if !files.contains(&name) {
            return;
        }
        let Some(digest) = fingerprints.get(&name) else {
            return;
        };
        if *verified
            .entry(name.clone())
            .or_insert_with(|| verified_source(workspace, &name, digest))
        {
            location["verified_local_path"] = serde_json::json!(workspace.root().join(name));
        }
    };
    for item in items {
        if let Some(primary) = item.get_mut("primary") {
            attach(primary);
        }
        if let Some(related) = item.get_mut("related").and_then(Value::as_array_mut) {
            for location in related {
                attach(location);
            }
        }
    }
}

pub(super) fn run(
    call: &PreparedCall,
    workspace: &Workspace,
    destination: &Destination,
    request: &Request,
    timeout: u64,
    cancel: &AtomicBool,
    update: impl FnMut(CommandUpdate),
) -> Result<(String, CommandReport, CommandOutput), ToolFailure> {
    let before = |message: &'static str| ToolFailure {
        message: message.into(),
        ran: Some(false),
    };
    let executable = analysis_program(workspace.root(), "ssh")
        .ok_or_else(|| before("cannot find an operator-installed SSH client"))?;
    let mapping = destination.endpoint.source_mapping.as_ref().filter(|m| {
        m.local_directory
            .canonicalize()
            .is_ok_and(|root| root == workspace.root())
    });
    let files = mapping.map_or(&[][..], |m| m.files.as_slice());
    let transport = destination.endpoint.diagnostic_command(
        &executable,
        &call.path,
        call.argv(),
        files,
        timeout,
    );
    let capture = diagnostics::retain_logs()
        .then(|| Capture::create(&workspace.cache))
        .transpose()
        .map_err(|_| before("cannot create private diagnostic logs"))?;
    let log = |name| {
        capture
            .as_ref()
            .map(|c| c.stream(name))
            .transpose()
            .map_err(|_| before("cannot open private diagnostic logs"))
    };
    let stdout = log("stdout.log")?;
    let stderr = log("stderr.log")?;
    let outcome = run_command::collect(
        run_command::Invocation {
            argv: &transport,
            cwd: workspace.root(),
            timeout_secs: timeout,
            toolchain_env: &["SSH_AUTH_SOCK".to_owned()],
            protocol_envelope: false,
        },
        cancel,
        update,
        move |input, _| receive(input, stdout, stderr),
        |mut input| io::copy(&mut input, &mut io::sink()),
    )
    .map_err(super::ssh_target::transport_failure)
    .and_then(|(process, response, _)| {
        let message = match process.exit_code {
            Some(0) => return Ok((process, response?)),
            Some(255) => "SSH transport failed or was interrupted. The remote command outcome is unknown.",
            Some(127) => "remote diagnostics unavailable: /usr/bin/python3 is required on the saved SSH target",
            _ => "remote diagnostics adapter did not complete. The remote command outcome is unknown.",
        };
        Err(message.into())
    });
    let (mut process, response) = match outcome {
        Ok(result) => result,
        Err(mut failure) => {
            if let Some(logs) = capture.and_then(Capture::keep_partial) {
                failure
                    .message
                    .push_str(&format!("\nPartial output: {logs}"));
            }
            return Err(failure);
        }
    };
    let (directory, completion, streams) = match response {
        Response::Refused(message) => return Err(before(message)),
        Response::Completed(dir, status, streams) => (dir, status, streams),
    };
    process.exit_code = (completion.status >= 0).then_some(completion.status);
    let summary = diagnostics::report_at(
        capture,
        request,
        call.argv(),
        Path::new(&directory.cwd),
        process.exit_code,
        streams,
        &directory.host,
    )
    .map_err(|_| ToolFailure {
        message: "cannot prepare remote diagnostic report".into(),
        ran: Some(true),
    })?;
    let mut document: Value = serde_json::from_str(&summary).map_err(|_| INVALID)?;
    document["ssh_target"] = Value::String(destination.name.clone());
    document["source_mapping"] = Value::String(
        if mapping.is_some() {
            "compare listed source files"
        } else {
            "no matching local checkout configured"
        }
        .into(),
    );
    if !document["raw_output"].is_null() {
        document["raw_output"]["location"] = Value::String("SSH client host".into());
    }
    attach_sources(
        &mut document,
        workspace,
        &directory,
        files,
        &completion.fingerprints,
    );
    let mut content = document.to_string();
    while content.len() > super::search_files::MAX_OUTPUT_BYTES {
        if document["diagnostics"]
            .as_array_mut()
            .and_then(Vec::pop)
            .is_none()
        {
            return Err("remote diagnostic metadata exceeds the output limit".into());
        }
        document["abbreviated"] = Value::Bool(true);
        content = document.to_string();
    }
    let detail = CommandOutput {
        stdout: content.clone(),
        stderr: String::new(),
        stdout_cut: false,
        stderr_cut: false,
    };
    Ok((content, process, detail))
}
