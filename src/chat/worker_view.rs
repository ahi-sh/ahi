//! Optional Rex presentation adapter for sub-agent sessions.
//!
//! Launches a full interactive `ahi tui --session <child-id>` inside a Rex
//! block via `terminal_host::Client` (`Operation::Start`, `focus: false`,
//! `shell: none`). Rex is strictly a viewer/attacher: closing the Rex block or
//! losing Rex never cancels, kills, or stalls the worker running in `ahi serve`.

use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::session::ChildTask;
use crate::terminal_host::{Client, Handle, Operation, Reply, Target};

const REX_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolve an explicit Rex target from environment variables.
/// `AHI_REX_SERVER` / `AHI_REX_SESSION` take precedence over inherited
/// `REX_SERVER` / `REX_SESSION`. Returns `None` when no Rex server is configured.
pub(super) fn rex_target_from_env() -> Option<Target> {
    rex_target_from(
        non_empty_env("AHI_REX_SERVER"),
        non_empty_env("AHI_REX_SESSION"),
        non_empty_env("REX_SERVER"),
        non_empty_env("REX_SESSION"),
    )
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn rex_target_from(
    ahi_server: Option<String>,
    ahi_session: Option<String>,
    rex_server: Option<String>,
    rex_session: Option<String>,
) -> Option<Target> {
    let server = ahi_server.or(rex_server)?;
    match ahi_session.or(rex_session) {
        Some(session) => Some(Target::Rex { server, session }),
        None => Some(Target::RexServer { server }),
    }
}

/// Whether `AHI_REX_AUTO_OPEN` opts into auto-opening a Rex block when a local
/// worker starts running. Defaults to `false`.
pub(super) fn auto_open_from_env() -> bool {
    non_empty_env("AHI_REX_AUTO_OPEN").is_some_and(|v| parse_bool_flag(&v))
}

fn parse_bool_flag(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Build exact argv for launching full interactive `ahi tui --session <id>`
/// inside a Rex block, pinning `--socket` when the parent uses a local socket.
pub(super) fn build_viewer_argv(
    ahi_exe: &Path,
    child_session: &str,
    socket: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        ahi_exe.display().to_string(),
        "tui".to_string(),
        "--session".to_string(),
        child_session.to_string(),
    ];
    if let Some(socket) = socket {
        argv.push("--socket".to_string());
        argv.push(socket.display().to_string());
    }
    argv
}

/// Resolve the current `ahi` binary as an absolute path suitable for
/// `terminal_host::Operation::Start`.
pub(super) fn current_ahi_exe() -> Result<PathBuf, String> {
    let exe = env::current_exe().map_err(|err| format!("cannot locate ahi executable: {err}"))?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// Select a child task by exact `task_id`, `child_session`, newest active
/// `label`, or newest matching `label`.
pub(super) fn select_task<'a>(tasks: &'a [ChildTask], selector: &str) -> Option<&'a ChildTask> {
    tasks
        .iter()
        .find(|t| t.task_id == selector || t.child_session == selector)
        .or_else(|| {
            tasks
                .iter()
                .rev()
                .find(|t| !t.status.is_terminal() && t.label == selector)
        })
        .or_else(|| tasks.iter().rev().find(|t| t.label == selector))
}

/// Launch an unfocused Rex block running full interactive `ahi tui --session <child_session>`.
pub(super) fn open_in_rex(
    target: Target,
    ahi_exe: &Path,
    cwd: &Path,
    child_session: &str,
    socket: Option<&Path>,
) -> Result<Handle, String> {
    if !crate::session::valid_id(child_session) {
        return Err(format!("invalid worker session id `{child_session}`"));
    }
    let op = Operation::Start {
        argv: build_viewer_argv(ahi_exe, child_session, socket),
        cwd: cwd.display().to_string(),
    };
    let client = Client::new(target)
        .and_then(|c| c.with_timeout(REX_OPEN_TIMEOUT))
        .map_err(|err| err.to_string())?;
    match client.execute(&op).map_err(|err| err.to_string())? {
        Reply::Started { terminal } => Ok(terminal),
        _ => Err("unexpected reply from Rex when opening worker pane".to_string()),
    }
}

/// Format a human-readable confirmation line for a created Rex handle.
pub(super) fn format_opened(label: &str, handle: &Handle) -> String {
    match &handle.target {
        Target::Rex { session, .. } => {
            format!(
                "opened worker [{label}] in Rex block {} (session {session})",
                handle.id
            )
        }
        Target::RexServer { server } => {
            format!(
                "opened worker [{label}] in Rex block {} (server {server})",
                handle.id
            )
        }
        Target::Hc { session, .. } => {
            format!(
                "opened worker [{label}] in terminal {} (session {session})",
                handle.id
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ChildTaskStatus;

    fn sample_task(id: &str, label: &str, session: &str, status: ChildTaskStatus) -> ChildTask {
        ChildTask {
            task_id: id.into(),
            label: label.into(),
            summary: "work".into(),
            child_session: session.into(),
            child_run: Some("r1".into()),
            connector: None,
            status,
            effects: None,
            detail: None,
        }
    }

    #[test]
    fn rex_target_prefers_ahi_overrides_and_falls_back_to_inherited_rex_env() {
        assert_eq!(rex_target_from(None, None, None, None), None);
        assert_eq!(
            rex_target_from(None, None, Some("srv".into()), None),
            Some(Target::RexServer {
                server: "srv".into()
            })
        );
        assert_eq!(
            rex_target_from(None, None, Some("srv".into()), Some("sess".into())),
            Some(Target::Rex {
                server: "srv".into(),
                session: "sess".into()
            })
        );
        assert_eq!(
            rex_target_from(
                Some("override-srv".into()),
                Some("override-sess".into()),
                Some("srv".into()),
                Some("sess".into())
            ),
            Some(Target::Rex {
                server: "override-srv".into(),
                session: "override-sess".into()
            })
        );
    }

    #[test]
    fn auto_open_flag_parses_truthy_values_only() {
        for truthy in ["1", "true", "TRUE", "yes", "on"] {
            assert!(parse_bool_flag(truthy), "{truthy}");
        }
        for falsy in ["", "0", "false", "no", "off", "maybe"] {
            assert!(!parse_bool_flag(falsy), "{falsy}");
        }
    }

    #[test]
    fn select_task_prefers_exact_id_then_newest_active_label() {
        let tasks = vec![
            sample_task(
                "t1",
                "reviewer",
                "11111111-1111-4111-8111-111111111111",
                ChildTaskStatus::Ok,
            ),
            sample_task(
                "t2",
                "reviewer",
                "22222222-2222-4222-8222-222222222222",
                ChildTaskStatus::Running,
            ),
        ];
        assert_eq!(select_task(&tasks, "t1").unwrap().task_id, "t1");
        assert_eq!(
            select_task(&tasks, "11111111-1111-4111-8111-111111111111")
                .unwrap()
                .task_id,
            "t1"
        );
        assert_eq!(select_task(&tasks, "reviewer").unwrap().task_id, "t2");
        assert!(select_task(&tasks, "missing").is_none());
    }

    #[test]
    fn rex_preview_builds_unfocused_interactive_tui_command_with_socket() {
        let child_session = "33333333-3333-4333-8333-333333333333";
        let argv = build_viewer_argv(
            Path::new("/usr/local/bin/ahi"),
            child_session,
            Some(Path::new("/tmp/ahi.sock")),
        );
        assert_eq!(
            argv,
            vec![
                "/usr/local/bin/ahi",
                "tui",
                "--session",
                child_session,
                "--socket",
                "/tmp/ahi.sock"
            ]
        );
        let client = Client::new(Target::Rex {
            server: "main".into(),
            session: "session:11111111-1111-4111-8111-111111111111".into(),
        })
        .unwrap();
        let preview = client
            .preview(&Operation::Start {
                argv: argv.clone(),
                cwd: "/workspace".into(),
            })
            .unwrap();
        let stdin = &preview["calls"][0]["stdin"];
        assert_eq!(stdin["focus"], serde_json::json!(false));
        assert_eq!(
            stdin["layout"]["block"]["options"]["shell"],
            serde_json::json!("none")
        );
        assert_eq!(
            stdin["layout"]["block"]["options"]["command"],
            serde_json::json!(argv)
        );
        assert_eq!(
            stdin["layout"]["block"]["options"]["exit"]["on_completion"],
            serde_json::json!(false)
        );
    }
}
