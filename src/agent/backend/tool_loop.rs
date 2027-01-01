//! One round of model tool calls: policy, operator approval, execution, and
//! results. Recording failures interrupt a batch before dependent work.
//!
//! Authority comes from two places only: rules in `ahi.tools.yaml` and
//! decisions received on the `ApprovalReply` channel the screen holds. Model
//! text, tool arguments, and tool output cannot add a rule or a grant.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::{ApprovalReply, ApprovalRequest, Caller, ProposedAction, ResponseEvent, ToolDecision};
use crate::agent::message::{ChatMessage, ToolPayload, TranscriptRole};
use crate::error::{Error, Result};
use crate::tool_policy::grants::{SessionGrant, SessionGrants};
use crate::tool_policy::{path_within, ActionPolicy, AuthorizedCall, Verdict};
use crate::tools::{self, Arguments, PreparedCall, ToolCall, Workspace};
use ahi_durable::{ToolDetail, ToolRecord};

pub(crate) const PREVIEW_LINES: usize = 8;
const PREVIEW_LINE_CHARS: usize = 200;

pub(super) const EXIT_OK: i32 = 0;
pub(super) const EXIT_ERROR: i32 = 1;
pub(super) const EXIT_DENIED: i32 = 126;

static NEXT_BATCH: AtomicU64 = AtomicU64::new(1);

/// What one turn brings to the runtime besides policy: who is asking, how
/// long the turn may take, and the flag that stops it.
pub(super) struct TurnContext {
    pub(super) recorded: bool,
    pub(super) frozen: Option<crate::tool_policy::ResolvedPolicy>,
    pub(super) scratch: crate::tools::Scratch,
    pub(super) local_delegator: Option<Arc<dyn crate::tools::delegate::LocalDelegator>>,
    pub(super) mode: crate::tool_policy::ExecutionMode,
    pub(super) reads: Vec<String>,
    pub(super) task: Option<String>,
    pub(super) profile: Option<String>,
    pub(super) resolved: Option<crate::agent::backend::Profile>,
    pub(super) caller: Caller,
    /// The turn's deadline: no call starts past it and a command's own
    /// timeout is clamped to what remains. `None` is unbounded.
    pub(super) deadline: Option<Instant>,
    /// The turn's cancel flag, shared with the stream reader. No call starts
    /// once it is set, and a running command is killed.
    pub(super) cancel: Arc<AtomicBool>,
}

pub(super) struct ToolRuntime {
    policy: ActionPolicy,
    projected_tools: Vec<crate::tool_policy::ProjectedCliTool>,
    workspace: Workspace,
    ssh_targets: tools::ssh_target::Targets,
    /// Where `audit.log` lives; every write appends a line there.
    state_dir: PathBuf,
    turn: TurnContext,
    advertised: Vec<String>,
    previous_read_ends: HashMap<String, usize>,
    /// Every skill both roots hold, for `load_skill`; names the policy does
    /// not approve are refused by the rule, not by their absence here.
    catalog: crate::skills::Catalog,
    /// Approved valid skills; schemas hide manual-only entries until selected.
    skills: Vec<crate::skills::Skill>,
    /// Manual-only skills are available only after an explicit reference this turn.
    explicit_skills: Vec<String>,
    gateway: String,
    destination: String,
    grants: SessionGrants,
}

struct Outcome {
    exit_code: i32,
    content: String,
    output: String,
    detail: Option<ToolDetail>,
    elapsed: Duration,
    record: Option<ToolRecord>,
}

/// `Run` carries an `AuthorizedCall` proof minted exclusively by `tool_policy`;
/// `Ask` carries the `Verdict::Ask` awaiting operator approval before minting.
enum Plan {
    Done(Box<Outcome>),
    Run(PreparedCall, AuthorizedCall),
    Ask(PreparedCall, Verdict),
}

impl ToolRuntime {
    /// `None` when no `ahi.tools.yaml` rule can approve a builtin tool, in
    /// which case no tool is advertised and the request is unchanged.
    /// `policy_file` is the operator's explicit `--tools` file; it replaces
    /// the working-directory lookup and must exist. Rule paths and tool
    /// confinement stay relative to `directory` either way.
    pub(super) fn load(
        paths: &crate::system_prompt::DiscoveryPaths<'_>,
        state: &crate::directories::Directories,
        gateway: &str,
        destination: &str,
        grants: SessionGrants,
        policy_file: Option<&Path>,
        turn: TurnContext,
    ) -> Result<Option<Self>> {
        let (policy, mut projected_tools) = match turn.frozen.clone() {
            Some(bundle) => (bundle.policy, bundle.projected_tools),
            None => {
                let bundle = crate::tool_policy::resolve_policy_bundle_with_config_dir(
                    paths.directory,
                    Some(&state.config),
                    policy_file,
                    &turn.mode,
                )?;
                (bundle.policy, bundle.projected_tools)
            }
        };
        if policy.rules.is_empty() {
            return Ok(None);
        }
        let mut workspace = Workspace::open(paths.directory, state)?;
        workspace.scratch = turn.scratch.clone();
        workspace.local_delegator = turn.local_delegator.clone();
        // Only the explicitly confirmed built-in mode unlocks host paths;
        // a workspace policy cannot name it and trust never implies it.
        if turn.mode.host_paths() {
            workspace.allow_host_paths();
        }
        let catalog = if turn.caller.origin == crate::agent::Origin::Delegate {
            crate::skills::Catalog::default()
        } else {
            crate::skills::enumerate(paths.repository, paths.operator_home)
        };
        let skills: Vec<crate::skills::Skill> = catalog
            .skills
            .iter()
            .filter(|skill| !matches!(policy.evaluate_skill(&skill.id()), Verdict::Deny { .. }))
            .cloned()
            .collect();
        let mut advertised = policy.advertised_tools();
        advertised.retain(|tool| turn.mode.allows(tool));
        if turn.local_delegator.is_none() {
            advertised.retain(|tool| tool != tools::DELEGATE);
        }
        if skills.is_empty() {
            advertised.retain(|tool| tool != tools::LOAD_SKILL);
        }
        if advertised.is_empty() {
            return Ok(None);
        }
        let ssh_targets = if advertised.iter().any(|tool| tool == tools::RUN_COMMAND) {
            tools::ssh_target::load(&state.config, &policy.ssh_targets())?
        } else {
            projected_tools.clear();
            Default::default()
        };
        projected_tools.retain(|tool| {
            tool.ssh_target
                .as_deref()
                .is_none_or(|target| ssh_targets.contains_key(target))
        });
        Ok(Some(Self {
            ssh_targets,
            workspace,
            state_dir: state.state.clone(),
            turn,
            policy,
            projected_tools,
            advertised,
            previous_read_ends: HashMap::new(),
            catalog,
            skills,
            explicit_skills: Vec::new(),
            gateway: gateway.to_string(),
            destination: destination.to_string(),
            grants,
        }))
    }

    pub(super) fn model_capabilities(&self) -> (Vec<tools::ToolSchema>, String) {
        let visible = |skill: &crate::skills::Skill| {
            !skill.disable_model_invocation || self.explicit_skills.contains(&skill.id())
        };
        let skills: Vec<_> = self.skills.iter().filter(|skill| visible(skill)).collect();
        let mut commands = if self
            .advertised
            .iter()
            .any(|name| name == tools::RUN_COMMAND)
        {
            crate::tool_policy::command_catalog_for_skills(
                &self.policy,
                self.catalog.skills.iter().filter(|skill| visible(skill)),
            )
        } else {
            Default::default()
        };
        commands
            .ssh_targets
            .retain(|name| self.ssh_targets.contains_key(name));
        let enabled: Vec<_> = self
            .advertised
            .iter()
            .filter(|tool| tool.as_str() != tools::LOAD_SKILL || !skills.is_empty())
            .filter(|tool| {
                tool.as_str() != tools::RUN_COMMAND
                    || commands.argv
                    || !commands.scripts.is_empty()
                    || !commands.ssh_targets.is_empty()
            })
            .cloned()
            .collect();
        let cli_summary = if commands.argv || !commands.ssh_targets.is_empty() {
            crate::tool_policy::cli_catalog_summary(&self.policy, &commands)
        } else {
            None
        };
        let mut schemas = tools::schemas(
            &enabled,
            &skills,
            &commands,
            cli_summary.as_deref(),
            self.turn.mode.host_paths(),
        );
        schemas.extend(tools::projected_schemas(&self.projected_tools));
        let advertised: Vec<_> = schemas.iter().map(|schema| schema.name.as_ref()).collect();
        let visible_skills: Vec<_> = skills.iter().map(|skill| skill.id()).collect();
        let mut details = self.policy.capability_details(
            &self.turn.mode,
            &advertised,
            &visible_skills,
            &commands,
        );
        let snippets: Vec<String> = self
            .projected_tools
            .iter()
            .filter_map(|tool| {
                tool.spec
                    .prompt_snippet
                    .as_deref()
                    .map(|snippet| format!("- {}: {snippet}", tool.spec.name))
            })
            .collect();
        if !snippets.is_empty() {
            details.push_str("\nProjected CLI tool guidance:\n");
            details.push_str(&snippets.join("\n"));
        }
        (schemas, details)
    }

    /// Explicit skills load before inference through the same approval and
    /// recording path as model-requested tool calls.
    pub(super) fn load_explicit(
        &mut self,
        names: Vec<String>,
        messages: &mut Vec<ChatMessage>,
        sender: &Sender<ResponseEvent>,
    ) -> Result<()> {
        if names.len() > crate::skills::MAX_SKILLS {
            return Err(Error::policy(
                "too many explicit skill references in one turn",
            ));
        }
        self.explicit_skills.clear();
        for name in names {
            if !self.explicit_skills.contains(&name) {
                self.explicit_skills.push(name);
            }
        }
        let batch = crate::session::run_id();
        let calls: Vec<_> = self
            .explicit_skills
            .iter()
            .enumerate()
            .map(|(index, name)| ToolCall {
                id: format!("skill_{batch}_{index}"),
                name: tools::LOAD_SKILL.to_string(),
                arguments: serde_json::Map::from_iter([(
                    "name".into(),
                    serde_json::Value::String(name.clone()),
                )]),
            })
            .collect();
        self.preload(
            calls,
            messages,
            sender,
            "an explicitly requested skill could not be loaded; no model request was sent",
            false,
        )
    }

    pub(super) fn load_reads(
        &mut self,
        messages: &mut Vec<ChatMessage>,
        sender: &Sender<ResponseEvent>,
    ) -> Result<()> {
        let batch = crate::session::run_id();
        let calls = self
            .turn
            .reads
            .iter()
            .enumerate()
            .map(|(index, path)| ToolCall {
                id: format!("read_{batch}_{index}"),
                name: tools::READ_FILE.to_string(),
                arguments: serde_json::Map::from_iter([(
                    "path".into(),
                    serde_json::Value::String(path.clone()),
                )]),
            })
            .collect();
        self.preload(
            calls,
            messages,
            sender,
            "an explicit read failed before inference",
            false,
        )
    }

    pub(super) fn run_command_preload(
        &mut self,
        argv: &[String],
        messages: &mut Vec<ChatMessage>,
        sender: &Sender<ResponseEvent>,
    ) -> Result<String> {
        let call = ToolCall {
            id: format!("cmd_{}", crate::session::run_id()),
            name: tools::RUN_COMMAND.into(),
            arguments: serde_json::Map::from_iter([("argv".into(), serde_json::json!(argv))]),
        };
        self.preload(
            vec![call],
            messages,
            sender,
            "task command failed before inference",
            true,
        )?;
        match messages.last().and_then(|m| m.detail.as_ref()) {
            Some(ahi_durable::ToolDetail::Command {
                stdout,
                stdout_cut: false,
                stderr_cut: false,
                exit_code: Some(0),
                ..
            }) => Ok(stdout.clone()),
            _ => Err(Error::policy("task command output was truncated")),
        }
    }

    fn preload(
        &mut self,
        calls: Vec<ToolCall>,
        messages: &mut Vec<ChatMessage>,
        sender: &Sender<ResponseEvent>,
        failure: &'static str,
        keep_command_detail: bool,
    ) -> Result<()> {
        emit(
            sender,
            ResponseEvent::ToolCallsRequested {
                calls: calls.clone(),
                native: None,
            },
        )?;
        let mut request = ChatMessage::new(TranscriptRole::Assistant, "");
        request.tool = Some(ToolPayload::Calls {
            calls: calls.clone(),
            native: None,
        });
        messages.push(request);
        let results = self.run_round_inner(&calls, sender, keep_command_detail)?;
        let failed = results
            .iter()
            .any(|message| message.role != (TranscriptRole::Tool { exit_code: EXIT_OK }));
        messages.extend(results);
        if failed {
            return Err(Error::policy(failure));
        }
        Ok(())
    }

    /// Decide and run one batch, emitting `ToolResult` then `ToolCallReturned`
    /// for every call in request order. Returns the `role: "tool"` messages.
    pub(super) fn run_round(
        &mut self,
        calls: &[ToolCall],
        sender: &Sender<ResponseEvent>,
    ) -> Result<Vec<ChatMessage>> {
        self.run_round_inner(calls, sender, false)
    }

    fn run_round_inner(
        &mut self,
        calls: &[ToolCall],
        sender: &Sender<ResponseEvent>,
        keep_command_detail: bool,
    ) -> Result<Vec<ChatMessage>> {
        let mut plans: Vec<Plan> = calls
            .iter()
            .map(|call| {
                match tools::prepare_with_projected(
                    call,
                    self.turn.mode.host_paths(),
                    &self.ssh_targets,
                    &self.projected_tools,
                ) {
                    Err(message) => Plan::Done(Box::new(error(&call.name, None, message))),
                    Ok(prepared) => self.plan(prepared),
                }
            })
            .collect();
        self.previous_read_ends.clear();
        self.confirm_recording(sender)?;
        let cancelled = self.ask(calls, &mut plans, sender)?;
        let mut messages = Vec::with_capacity(calls.len());
        let mut reads = Vec::new();
        for (call, plan) in calls.iter().zip(plans) {
            let plan = match plan {
                Plan::Run(prepared, rule) if !cancelled && is_parallel_read_tool(prepared.tool) => {
                    reads.push((call, prepared, rule));
                    continue;
                }
                barrier => barrier,
            };
            self.finish_reads(&mut reads, sender, &mut messages)?;
            let outcome = match plan {
                Plan::Done(outcome) => *outcome,
                // A cancelled batch runs nothing further, including calls that
                // rules alone had approved: the operator walked away from it.
                Plan::Ask(prepared, _) | Plan::Run(prepared, _) if cancelled => {
                    denied(&prepared, "approval cancelled")
                }
                Plan::Ask(prepared, _) => denied(&prepared, "approval cancelled"),
                Plan::Run(prepared, rule) => self.run(&prepared, &rule, |update| {
                    let call_id = call.id.clone();
                    let _ = sender.send(match update {
                        tools::CommandUpdate::Started => ResponseEvent::CommandStarted { call_id },
                        tools::CommandUpdate::Stdout(bytes) => {
                            ResponseEvent::CommandStdout { call_id, bytes }
                        }
                    });
                }),
            };
            messages.push(deliver(call, outcome, sender, keep_command_detail)?);
            self.confirm_recording(sender)?;
        }
        self.finish_reads(&mut reads, sender, &mut messages)?;
        if cancelled {
            return Err(Error::new(
                "tool approval was cancelled; no further calls ran",
            ));
        }
        Ok(messages)
    }

    fn confirm_recording(&self, sender: &Sender<ResponseEvent>) -> Result<()> {
        if !self.turn.recorded {
            return Ok(());
        }
        super::confirm_recording(sender, ResponseEvent::ConfirmRecording)
    }

    fn finish_reads(
        &mut self,
        reads: &mut Vec<(&ToolCall, PreparedCall, AuthorizedCall)>,
        sender: &Sender<ResponseEvent>,
        messages: &mut Vec<ChatMessage>,
    ) -> Result<()> {
        let start = messages.len();
        let width = self.workspace.parallelism;
        for group in reads.chunks(width) {
            self.workspace.parallelism = width / group.len();
            let ((first, prepared, rule), remaining) = group.split_first().expect("nonempty chunk");
            let delivered = thread::scope(|scope| {
                let workers: Vec<_> = remaining
                    .iter()
                    .map(|(_, prepared, rule)| {
                        thread::Builder::new()
                            .spawn_scoped(scope, || self.run(prepared, rule, |_| {}))
                    })
                    .collect();
                messages.push(deliver(
                    first,
                    self.run(prepared, rule, |_| {}),
                    sender,
                    false,
                )?);
                for ((call, prepared, rule), worker) in remaining.iter().zip(workers) {
                    let outcome = match worker {
                        Ok(handle) => handle.join().unwrap_or_else(|_| {
                            error(prepared.tool, Some(prepared.target()), "read worker failed")
                        }),
                        Err(_) => self.run(prepared, rule, |_| {}),
                    };
                    messages.push(deliver(call, outcome, sender, false)?);
                }
                Ok(())
            });
            self.workspace.parallelism = width;
            delivered?;
            self.confirm_recording(sender)?;
        }
        if self
            .advertised
            .iter()
            .any(|tool| tool == tools::SEARCH_FILES)
        {
            for ((_, prepared, _), message) in reads.iter().zip(&messages[start..]) {
                if let (
                    Arguments::Read { slices: None, .. },
                    Some(ToolDetail::Read { offset, lines, .. }),
                ) = (&prepared.arguments, &message.detail)
                {
                    self.previous_read_ends
                        .insert(prepared.path.clone(), offset.unwrap_or(1) - 1 + lines);
                }
            }
        }
        reads.clear();
        Ok(())
    }

    fn plan(&self, mut prepared: PreparedCall) -> Plan {
        if let Arguments::Read {
            offset: Some(first),
            slices: None,
            suggest_search,
            ..
        } = &mut prepared.arguments
        {
            *suggest_search = self
                .previous_read_ends
                .get(&prepared.path)
                .is_some_and(|last| *first == last + 1);
        }
        if !self.turn.mode.allows(prepared.tool) {
            return Plan::Done(Box::new(denied(
                &prepared,
                "Plan blocks workspace writes, commands and delegation",
            )));
        }
        if prepared.tool == tools::DELEGATE {
            if let Some(error) = tools::delegate::configuration_error() {
                return Plan::Done(Box::new(denied(&prepared, error)));
            }
            if self.turn.local_delegator.is_none() {
                return Plan::Done(Box::new(denied(
                    &prepared,
                    "local delegation requires a recorded parent session",
                )));
            }
        }
        if prepared.tool == tools::LOAD_SKILL
            && self
                .catalog
                .get(prepared.target())
                .is_some_and(|skill| skill.disable_model_invocation)
            && !self
                .explicit_skills
                .iter()
                .any(|name| name == prepared.target())
        {
            return Plan::Done(Box::new(denied(
                &prepared,
                "manual-only skill requires an explicit selection this turn",
            )));
        }
        if let Arguments::Command {
            projected_read_paths,
            projected_write_paths,
            ..
        } = &prepared.arguments
        {
            for path in projected_read_paths {
                if let Verdict::Deny {
                    rule_id: Some(rule),
                } = self.policy.evaluate(tools::READ_FILE, path, &[])
                {
                    return Plan::Done(Box::new(denied(
                        &prepared,
                        &format!("denied by rule {rule}"),
                    )));
                }
            }
            for path in projected_write_paths {
                if let Verdict::Deny {
                    rule_id: Some(rule),
                } = self.policy.evaluate(tools::WRITE_FILE, path, &[])
                {
                    return Plan::Done(Box::new(denied(
                        &prepared,
                        &format!("denied by rule {rule}"),
                    )));
                }
            }
        }
        let verdict = match &prepared.arguments {
            Arguments::Command {
                ssh: Some(destination),
                argv,
                ..
            } => self
                .policy
                .evaluate_ssh(&destination.name, &prepared.path, argv),
            Arguments::SkillCommand { argv, .. } => {
                self.policy
                    .evaluate_skill_command(&argv[0], &argv[1], &prepared.path, &argv[2..])
            }
            Arguments::Skill { .. } => self.policy.evaluate_skill(prepared.target()),
            _ => {
                let paths = prepared.policy_paths();
                self.policy
                    .evaluate_paths(prepared.tool, &paths, prepared.argv())
            }
        };
        match verdict {
            Verdict::Deny {
                rule_id: Some(rule),
            } => Plan::Done(Box::new(denied(
                &prepared,
                &format!("denied by rule {rule}"),
            ))),
            Verdict::Deny { rule_id: None } => Plan::Done(Box::new(denied(
                &prepared,
                "no policy rule allows this call",
            ))),
            verdict @ Verdict::Approve { .. } => {
                let auth = AuthorizedCall::from_approve(verdict)
                    .expect("Approve verdict mints AuthorizedCall");
                Plan::Run(prepared, auth)
            }
            verdict @ Verdict::Ask { .. } if self.granted(&prepared) => {
                let auth = AuthorizedCall::from_session_grant(verdict, true)
                    .expect("matched session grant mints AuthorizedCall");
                Plan::Run(prepared, auth)
            }
            verdict @ Verdict::Ask { .. } => Plan::Ask(prepared, verdict),
        }
    }

    /// The approving command rule's toolchain pass-through list and optional
    /// executable SHA-256 pin, looked up once and only for command calls.
    fn command_rule_settings(
        &self,
        prepared: &PreparedCall,
        rule_id: &str,
    ) -> (&[String], Option<&str>) {
        if !matches!(
            prepared.arguments,
            Arguments::Command { .. } | Arguments::SkillCommand { .. }
        ) {
            return (&[], None);
        }
        self.policy.rule(rule_id).map_or((&[], None), |rule| {
            (&rule.toolchain_env, rule.command_sha256.as_deref())
        })
    }

    fn granted(&self, prepared: &PreparedCall) -> bool {
        let skill_script = matches!(prepared.arguments, Arguments::SkillCommand { .. });
        let paths = prepared.policy_paths();
        self.grants.lock().is_ok_and(|grants| {
            paths.iter().all(|path| {
                grants.iter().any(|grant| {
                    grant.mode == self.turn.mode
                        && grant.root == self.workspace.root()
                        && grant.gateway == self.gateway
                        && grant.destination == self.destination
                        && grant.tool == prepared.tool
                        && path_within(&grant.prefix, path)
                        && grant.ssh
                            == prepared
                                .ssh()
                                .map(tools::ssh_target::Destination::grant_scope)
                        && grant.skill_script == skill_script
                        && if skill_script {
                            prepared.argv() == grant.argv
                        } else {
                            prepared.argv().starts_with(&grant.argv)
                        }
                })
            })
        })
    }

    /// Ask the operator about every `Plan::Ask`. Returns whether the batch was
    /// cancelled (reply dropped or malformed); cancelled calls stay `Ask`.
    fn ask(
        &mut self,
        calls: &[ToolCall],
        plans: &mut [Plan],
        sender: &Sender<ResponseEvent>,
    ) -> Result<bool> {
        let pending: Vec<usize> = plans
            .iter()
            .enumerate()
            .filter_map(|(index, plan)| matches!(plan, Plan::Ask(..)).then_some(index))
            .collect();
        if pending.is_empty() {
            return Ok(false);
        }
        let proposed = pending
            .iter()
            .map(|&index| {
                let Plan::Ask(prepared, _) = &plans[index] else {
                    unreachable!("pending holds only Ask plans")
                };
                ProposedAction {
                    call_id: calls[index].id.clone(),
                    tool: prepared.tool.to_string(),
                    target: prepared.target().to_string(),
                    grant_prefix: prepared.grant_prefix(),
                    detail: prepared.detail(),
                }
            })
            .collect();
        let batch = NEXT_BATCH.fetch_add(1, Ordering::Relaxed);
        let (reply, decisions) = mpsc::channel();
        emit(
            sender,
            ResponseEvent::ToolApprovalRequested(ApprovalRequest {
                batch,
                calls: proposed,
                reply: ApprovalReply::new(batch, reply),
            }),
        )?;
        let decisions = match decisions.recv() {
            Ok(decisions) if decisions.len() == pending.len() => decisions,
            _ => return Ok(true),
        };
        self.confirm_recording(sender)?;
        for (index, decision) in pending.into_iter().zip(decisions) {
            let Plan::Ask(prepared, verdict) =
                std::mem::replace(&mut plans[index], Plan::Done(Box::new(empty())))
            else {
                unreachable!("pending holds only Ask plans")
            };
            plans[index] = match decision {
                ToolDecision::Approve => {
                    let auth = AuthorizedCall::from_operator_approval(verdict, true)
                        .expect("operator approval on Ask mints AuthorizedCall");
                    Plan::Run(prepared, auth)
                }
                ToolDecision::ApproveForSession => {
                    let auth = AuthorizedCall::from_operator_approval(verdict, true)
                        .expect("operator session approval on Ask mints AuthorizedCall");
                    // A whole-workspace grant is never offered for a path
                    // tool; treat one as once. A command grant is the asking
                    // rule's argv prefix under the call's directory, which
                    // may be the root.
                    let prefix = prepared.grant_prefix();
                    let argv = self
                        .policy
                        .rule(auth.rule_id())
                        .and_then(|rule| rule.argv.clone())
                        .unwrap_or_default();
                    // A skill grant is the name alone (`argv`), under the
                    // root, like a command grant for a rule without a path.
                    let skill_script = matches!(prepared.arguments, Arguments::SkillCommand { .. });
                    if !prefix.is_empty()
                        || matches!(prepared.tool, tools::RUN_COMMAND | tools::LOAD_SKILL)
                    {
                        if let Ok(mut grants) = self.grants.lock() {
                            grants.push(SessionGrant {
                                root: self.workspace.root().to_path_buf(),
                                mode: self.turn.mode.clone(),
                                gateway: self.gateway.clone(),
                                destination: self.destination.clone(),
                                tool: prepared.tool.to_string(),
                                prefix,
                                skill_script,
                                ssh: prepared
                                    .ssh()
                                    .map(tools::ssh_target::Destination::grant_scope),
                                argv: if skill_script || prepared.tool == tools::LOAD_SKILL {
                                    prepared.argv().to_vec()
                                } else {
                                    argv
                                },
                            });
                        }
                    }
                    Plan::Run(prepared, auth)
                }
                ToolDecision::Deny => {
                    Plan::Done(Box::new(denied(&prepared, "denied by the operator")))
                }
                ToolDecision::Unattended => Plan::Done(Box::new(denied(
                    &prepared,
                    "this call needs operator approval and no operator is attending the turn",
                ))),
            };
        }
        Ok(false)
    }

    fn run(
        &self,
        prepared: &PreparedCall,
        auth: &AuthorizedCall,
        command_update: impl FnMut(tools::CommandUpdate),
    ) -> Outcome {
        // A cancelled turn runs nothing more. The stream reader and the
        // round loop check the same flag, but a batch is several calls, and
        // the flag can be set between two of them.
        if self.turn.cancel.load(Ordering::Relaxed) {
            return denied(prepared, "turn cancelled before this call started");
        }
        let (toolchain_env, command_sha256) = self.command_rule_settings(prepared, auth.rule_id());
        let started = Instant::now();
        // The turn's deadline bounds every call: nothing starts past it, and a
        // program gets at most the time that remains, so a timeout means what
        // it says even for a command that asked for ten minutes.
        let bounded: std::borrow::Cow<'_, PreparedCall> = if let Some(deadline) = self.turn.deadline
        {
            let remaining = deadline.saturating_duration_since(started);
            if remaining.is_zero() {
                return error(
                    prepared.tool,
                    Some(prepared.target()),
                    "deadline reached: the turn's time ran out before this call started",
                );
            }
            if matches!(
                prepared.arguments,
                Arguments::Command { .. } | Arguments::SkillCommand { .. }
            ) {
                let mut cloned = prepared.clone();
                if let Arguments::Command { timeout_secs, .. }
                | Arguments::SkillCommand { timeout_secs, .. } = &mut cloned.arguments
                {
                    *timeout_secs = (*timeout_secs).min(remaining.as_secs().max(1));
                }
                std::borrow::Cow::Owned(cloned)
            } else {
                std::borrow::Cow::Borrowed(prepared)
            }
        } else {
            std::borrow::Cow::Borrowed(prepared)
        };
        let executed = tools::execute(
            auth,
            &bounded,
            &self.workspace,
            &self.catalog,
            toolchain_env,
            command_sha256,
            &self.turn.cancel,
            command_update,
        );
        let elapsed = started.elapsed();
        match executed {
            Ok(tools::Executed {
                content,
                write,
                command,
                delegation,
                skill,
                detail,
            }) => {
                let mut record = None;
                if let Some(report) = write {
                    record = Some(self.record_write(prepared, &report, "ok"));
                }
                if let Some(report) = skill {
                    record = Some(self.record_skill(&report, "ok"));
                }
                let exit_code = if let Some(report) = command {
                    let code = report.exit_code.unwrap_or(-1);
                    record = Some(self.record_command(
                        prepared,
                        &report,
                        if code == 0 { "ok" } else { "failed" },
                        Some(true),
                    ));
                    code
                } else {
                    EXIT_OK
                };
                if let Some(report) = delegation {
                    record = Some(self.record_delegation(&report, "ok"));
                }
                Outcome {
                    exit_code,
                    output: format!(
                        "{} {}\n{}",
                        prepared.tool,
                        prepared.target(),
                        preview(&content, detail.as_ref())
                    ),
                    content,
                    detail,
                    elapsed,
                    record,
                }
            }
            Err(failure) => {
                let mut record = None;
                if matches!(
                    prepared.tool,
                    tools::EDIT_FILE | tools::EDIT_LINES | tools::WRITE_FILE
                ) {
                    let none = tools::WriteReport {
                        before: None,
                        after: String::new(),
                        lines_added: 0,
                        lines_removed: 0,
                    };
                    record = Some(self.record_write(prepared, &none, &failure.message));
                }
                if prepared.tool == tools::RUN_COMMAND {
                    let none = tools::CommandReport {
                        exit_code: None,
                        duration_ms: 0,
                        env_names: Vec::new(),
                    };
                    record =
                        Some(self.record_command(prepared, &none, &failure.message, failure.ran));
                }
                if prepared.tool == tools::LOAD_SKILL {
                    let none = tools::SkillReport {
                        name: prepared.target().to_string(),
                        root: String::new(),
                        file: match &prepared.arguments {
                            Arguments::Skill { file, .. } => file.clone(),
                            _ => None,
                        },
                        sha256: String::new(),
                        bytes: 0,
                    };
                    record = Some(self.record_skill(&none, &failure.message));
                }
                if prepared.tool == tools::DELEGATE {
                    let none = tools::delegate::DelegationReport {
                        via: vec!["local".into()],
                        worker: prepared.target().to_string(),
                        session: String::new(),
                        run_id: String::new(),
                        status: "failed".to_string(),
                        effects: "unknown".to_string(),
                        duration_ms: elapsed.as_millis(),
                    };
                    record = Some(self.record_delegation(&none, &failure.message));
                }
                let mut outcome = error(prepared.tool, Some(prepared.target()), &failure.message);
                outcome.elapsed = elapsed;
                outcome.record = record;
                outcome
            }
        }
    }

    /// The record of one attempted write: path and hashes, never contents.
    /// Its audit line is appended on the way; a failure to log does not undo
    /// a write that already happened.
    fn record_write(
        &self,
        prepared: &PreparedCall,
        report: &tools::WriteReport,
        outcome: &str,
    ) -> ToolRecord {
        let record = ToolRecord::Write {
            tool: prepared.tool.to_string(),
            path: prepared.target().to_string(),
            outcome: outcome.to_string(),
            before: report.before.clone(),
            after: (!report.after.is_empty()).then(|| report.after.clone()),
            lines_added: report.lines_added,
            lines_removed: report.lines_removed,
        };
        self.audit(&record, &[]);
        record
    }

    /// The record of one attempted command: argv, cwd, exit code, duration.
    /// Its audit line adds the environment names; output is never logged.
    fn record_command(
        &self,
        prepared: &PreparedCall,
        report: &tools::CommandReport,
        outcome: &str,
        ran: Option<bool>,
    ) -> ToolRecord {
        let record = ToolRecord::Command {
            argv: prepared.recorded_argv().into_owned(),
            cwd: match prepared.ssh() {
                Some(destination) => format!(
                    "SSH {} ({})",
                    destination.name,
                    destination.endpoint.location(&prepared.path)
                ),
                None => prepared.path.clone(),
            },
            outcome: outcome.to_string(),
            ran,
            exit_code: report.exit_code,
            duration_ms: report.duration_ms,
        };
        self.audit(&record, &report.env_names);
        record
    }

    /// The record of one skill load: name, root, file, hash, size. Never
    /// the text.
    fn record_skill(&self, report: &tools::SkillReport, outcome: &str) -> ToolRecord {
        let record = ToolRecord::Skill {
            name: report.name.clone(),
            root: report.root.clone(),
            file: report.file.clone(),
            outcome: outcome.to_string(),
            sha256: report.sha256.clone(),
            bytes: report.bytes,
        };
        self.audit(&record, &[]);
        record
    }

    /// The record of one delegation: the worker, its session and run, the
    /// status and effects it reported. Never the task text or the answer.
    fn record_delegation(
        &self,
        report: &tools::delegate::DelegationReport,
        outcome: &str,
    ) -> ToolRecord {
        let record = ToolRecord::Delegate {
            via: report.via.clone(),
            worker: report.worker.clone(),
            session: report.session.clone(),
            run_id: report.run_id.clone(),
            outcome: outcome.to_string(),
            status: report.status.clone(),
            effects: report.effects.clone(),
            duration_ms: report.duration_ms,
        };
        self.audit(&record, &[]);
        record
    }

    /// One audit line derived from a record, so the two cannot drift.
    fn audit(&self, record: &ToolRecord, env_names: &[String]) {
        let caller = &self.turn.caller;
        let _ = match record {
            ToolRecord::Write {
                tool,
                path,
                outcome,
                before,
                after,
                lines_added,
                lines_removed,
            } => crate::execution::audit::append_write(
                &self.state_dir,
                &crate::execution::audit::WriteEvent {
                    origin: caller.origin.as_str(),
                    run_id: caller.run_id.as_deref(),
                    tool,
                    repo: self.workspace.root(),
                    path,
                    outcome,
                    before: before.as_deref(),
                    after: after.as_deref(),
                    lines_added: *lines_added,
                    lines_removed: *lines_removed,
                },
            ),
            ToolRecord::Command {
                argv,
                cwd,
                outcome,
                exit_code,
                duration_ms,
                ran: _,
            } => crate::execution::audit::append_command(
                &self.state_dir,
                &crate::execution::audit::CommandEvent {
                    origin: caller.origin.as_str(),
                    run_id: caller.run_id.as_deref(),
                    repo: self.workspace.root(),
                    argv,
                    cwd,
                    outcome,
                    exit_code: *exit_code,
                    duration_ms: *duration_ms,
                    env_names,
                },
            ),
            ToolRecord::Skill {
                name,
                root,
                file,
                outcome,
                sha256,
                bytes,
            } => crate::execution::audit::append_skill(
                &self.state_dir,
                &crate::execution::audit::SkillEvent {
                    origin: caller.origin.as_str(),
                    run_id: caller.run_id.as_deref(),
                    repo: self.workspace.root(),
                    name,
                    root,
                    file: file.as_deref(),
                    outcome,
                    sha256,
                    bytes: *bytes,
                },
            ),
            ToolRecord::Delegate {
                via,
                worker,
                session,
                run_id,
                outcome,
                status,
                effects,
                duration_ms,
            } => crate::execution::audit::append_delegate(
                &self.state_dir,
                &crate::execution::audit::DelegateEvent {
                    origin: caller.origin.as_str(),
                    run_id: caller.run_id.as_deref(),
                    repo: self.workspace.root(),
                    via,
                    worker,
                    session,
                    worker_run_id: run_id,
                    outcome,
                    status,
                    effects,
                    duration_ms: *duration_ms,
                },
            ),
        };
    }
}

fn deliver(
    call: &ToolCall,
    outcome: Outcome,
    sender: &Sender<ResponseEvent>,
    keep_command_detail: bool,
) -> Result<ChatMessage> {
    let mut message = ChatMessage::new(
        TranscriptRole::Tool {
            exit_code: outcome.exit_code,
        },
        &outcome.output,
    );
    message.tool = Some(ToolPayload::Result {
        call_id: call.id.clone(),
        name: call.name.clone(),
        content: outcome.content.clone(),
    });
    // Only keep lightweight metadata that the turn loop itself inspects on
    // `results` (`ToolDetail::Read` for consecutive-page hints, and
    // `ToolDetail::Command` during task preloads). Never clone multi-megabyte
    // `ToolDetail::Write` before/after buffers into `ContextManager.messages`;
    // the full `outcome.detail` moves directly into `ResponseEvent::ToolResult`.
    message.detail = match &outcome.detail {
        Some(detail @ ToolDetail::Read { .. }) => Some(detail.clone()),
        Some(detail @ ToolDetail::Command { .. }) if keep_command_detail => Some(detail.clone()),
        _ => None,
    };
    message.elapsed = Some(outcome.elapsed);
    emit(
        sender,
        ResponseEvent::ToolResult {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            output: outcome.output,
            content: outcome.content,
            exit_code: outcome.exit_code,
            detail: outcome.detail,
            elapsed: outcome.elapsed,
            record: outcome.record.map(Box::new),
        },
    )?;
    emit(sender, ResponseEvent::ToolCallReturned)?;
    Ok(message)
}

fn empty() -> Outcome {
    Outcome {
        exit_code: EXIT_ERROR,
        content: String::new(),
        output: String::new(),
        detail: None,
        elapsed: Duration::ZERO,
        record: None,
    }
}

/// `target` is shown only once arguments were prepared; raw arguments never are.
fn error(tool: &str, target: Option<&str>, message: &str) -> Outcome {
    let label = target.map_or_else(|| tool.to_string(), |target| format!("{tool} {target}"));
    Outcome {
        exit_code: EXIT_ERROR,
        content: format!("error: {message}"),
        output: format!("{label}: {message}"),
        detail: None,
        elapsed: Duration::ZERO,
        record: None,
    }
}

fn denied(prepared: &PreparedCall, reason: &str) -> Outcome {
    Outcome {
        exit_code: EXIT_DENIED,
        content: format!("denied: {reason}"),
        output: format!("{} {}: {reason}", prepared.tool, prepared.target()),
        detail: None,
        elapsed: Duration::ZERO,
        record: None,
    }
}

fn preview(content: &str, detail: Option<&ToolDetail>) -> String {
    use std::fmt::Write as _;

    if content.is_empty() {
        return "(empty)".to_string();
    }
    let mut out = String::with_capacity(content.len().min(PREVIEW_LINES * 80));
    let mut remaining = content;
    let mut shown = 0usize;
    while shown < PREVIEW_LINES && !remaining.is_empty() {
        let (raw_line, rest) = match memchr::memchr(b'\n', remaining.as_bytes()) {
            Some(nl) => (&remaining[..nl], &remaining[nl + 1..]),
            None => (remaining, ""),
        };
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line = match detail {
            Some(ToolDetail::Read { lines, .. }) if (1..=*lines).contains(&shown) => {
                line.split_once(" | ").map_or(line, |(_, text)| text)
            }
            _ => line,
        };
        if shown > 0 {
            out.push('\n');
        }
        if line.len() <= PREVIEW_LINE_CHARS {
            out.push_str(line);
        } else if let Some((cutoff, _)) = line.char_indices().nth(PREVIEW_LINE_CHARS) {
            out.push_str(&line[..cutoff]);
            out.push('…');
        } else {
            out.push_str(line);
        }
        remaining = rest;
        shown += 1;
    }
    if !remaining.is_empty() {
        let more = memchr::memchr_iter(b'\n', remaining.as_bytes()).count()
            + usize::from(!remaining.ends_with('\n'));
        if more > 0 {
            let _ = write!(out, "\n… {more} more lines");
        }
    }
    out
}

fn is_parallel_read_tool(tool: &str) -> bool {
    matches!(
        tool,
        tools::READ_FILE
            | tools::LIST_DIR
            | tools::FIND_FILES
            | tools::SEARCH_FILES
            | tools::GIT_INSPECT
    )
}

fn emit(sender: &Sender<ResponseEvent>, event: ResponseEvent) -> Result<()> {
    sender
        .send(event)
        .map_err(|_| Error::new("model response receiver closed"))
}
