use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{walk, Workspace};

pub(in crate::tools) fn temporary_directory(
    workspace_root: &Path,
) -> Result<tempfile::TempDir, &'static str> {
    let temporary = std::env::temp_dir()
        .canonicalize()
        .map_err(|_| "cannot locate temporary storage for analysis")?;
    let repository = crate::system_prompt::DiscoveryPaths::discover(workspace_root, None)
        .map_err(|_| "cannot determine workspace for analysis")?
        .repository;
    if temporary.starts_with(repository) {
        return Err("analysis needs temporary storage outside the repository");
    }
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder
        .prefix("ahi-analysis-")
        .tempdir_in(temporary)
        .map_err(|_| "cannot create temporary storage for analysis")
}

pub(in crate::tools) fn snapshot(
    workspace: &Workspace,
    scope: &str,
    destination: &Path,
    accepts: impl Fn(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<HashSet<String>, &'static str> {
    let directory = workspace.resolve(scope)?;
    let tree = walk::walk(workspace, &directory, scope)?;
    let mut remaining = 32 * 1024 * 1024;
    let mut selected = HashSet::new();
    for relative in tree.files().filter(|path| accepts(path)) {
        if cancel.load(Ordering::Relaxed) {
            return Err("analysis cancelled");
        }
        if crate::tool_policy::normalize_relative_path(relative).as_deref() != Some(relative) {
            continue;
        }
        let file = workspace.open_read(relative)?;
        let limit_error = "analysis source limit reached; narrow the selected directory";
        if file.size > remaining || selected.len() >= 8192 {
            return Err(limit_error);
        }
        let name = walk::below(relative, scope);
        let path = destination.join(name);
        let error = "cannot stage source for analysis";
        fs::create_dir_all(path.parent().ok_or(error)?).map_err(|_| error)?;
        let mut out = fs::File::create_new(path).map_err(|_| error)?;
        let bytes =
            std::io::copy(&mut file.file.take(remaining + 1), &mut out).map_err(|_| error)?;
        remaining = remaining.checked_sub(bytes).ok_or(limit_error)?;
        selected.insert(name.to_owned());
    }
    Ok(selected)
}

/// Run an analysis provider and read its standard output.
pub(in crate::tools) fn run<T: Send>(
    command: Command,
    cancel: &AtomicBool,
    read: impl FnOnce(Box<dyn Read + Send>) -> Result<T, &'static str> + Send,
) -> Result<(ExitStatus, T), &'static str> {
    execute(command, cancel, false, read)
}

/// Run an analysis provider and read its standard error instead, for
/// diagnostics the provider never writes to standard output.
pub(in crate::tools) fn run_stderr<T: Send>(
    command: Command,
    cancel: &AtomicBool,
    read: impl FnOnce(Box<dyn Read + Send>) -> Result<T, &'static str> + Send,
) -> Result<(ExitStatus, T), &'static str> {
    execute(command, cancel, true, read)
}

fn execute<T: Send>(
    mut command: Command,
    cancel: &AtomicBool,
    stderr: bool,
    read: impl FnOnce(Box<dyn Read + Send>) -> Result<T, &'static str> + Send,
) -> Result<(ExitStatus, T), &'static str> {
    if cancel.load(Ordering::Relaxed) {
        return Err("analysis cancelled");
    }
    let (piped, discarded) = (Stdio::piped, Stdio::null);
    command
        .stdin(Stdio::null())
        .stdout(if stderr { discarded() } else { piped() })
        .stderr(if stderr { piped() } else { discarded() });
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "cannot start analysis provider")?;
    let stream: Box<dyn Read + Send> = if stderr {
        Box::new(child.stderr.take().expect("analysis stderr is piped"))
    } else {
        Box::new(child.stdout.take().expect("analysis stdout is piped"))
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    thread::scope(|scope| {
        let reader = scope.spawn(move || read(stream));
        let status = loop {
            if cancel.load(Ordering::Relaxed) {
                break Err("analysis cancelled");
            }
            if Instant::now() >= deadline {
                break Err("analysis timed out; narrow the selected directory");
            }
            match child.try_wait() {
                Ok(Some(status)) if reader.is_finished() => break Ok(status),
                Ok(_) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break Err("cannot wait for analysis provider"),
            }
        };
        if status.is_err() {
            ahi_unix::kill_process_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok((
            status?,
            reader.join().map_err(|_| "cannot read analysis output")??,
        ))
    })
}
