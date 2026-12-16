# Model instructions and capabilities

ahi prepares one instruction snapshot for each turn. Chat and `ahi exec` use the same local runtime. A queued prompt starts a new turn and receives a new snapshot.

The request contains the compiled core instructions, a summary of the effective capabilities, operator instructions, repository instructions, and conversation history. Tools remain structured provider definitions. Loaded skills remain tool results.

## Instruction sources and precedence

| Source | Location | Use |
| --- | --- | --- |
| Core instructions | Compiled in `src/system_prompt.rs` | Define the assistant's general behavior. |
| Effective capabilities | Generated from the resolved mode policy | Explain available tools and the limits enforced by the runtime. |
| Operator instructions | `~/.agents/AGENTS.md` | Supply personal defaults across workspaces. The home directory belongs to the process executing the turn. |
| Repository instructions | `AGENTS.md` at the Git worktree root | Supply project guidance. Outside Git, ahi uses `AGENTS.md` in the requested working directory. |
| Operator skills | `~/.agents/skills/<name>/SKILL.md` | Supply shared skills that are loaded on demand. |
| Repository skills | `.agents/skills/<name>/SKILL.md` | Supply project skills that are loaded on demand. |

These locations use shared harness conventions. Repository-root `AGENTS.md` follows the [open AGENTS.md format](https://agents.md/). The `.agents/skills` directories follow the [cross-client skill discovery convention](https://agentskills.io/client-implementation/adding-skills-support#where-to-scan).

`~/.agents/AGENTS.md` is ahi's provider-neutral operator instruction location. It is a project convention, not a global path mandated by the AGENTS.md format. Instruction and skill discovery do not depend on the selected model provider. Company-specific harness directories are not searched as fallbacks.

Direct operator requests take precedence over file-based guidance within the enforced limits. Repository guidance takes precedence over operator defaults for project matters. Instruction files cannot approve a tool call, change execution mode, or add a policy grant.

For example, operator instructions can request concise reports. A repository can require a detailed verification section for changes in that project. Both apply until a direct request changes the reporting requirement. A repository instruction to execute a command still requires an approving mode policy.

Starting in a Git subdirectory loads the `AGENTS.md` beside that worktree’s `.git` entry. If the entry is a file, ahi resolves its `gitdir:` path relative to the file’s directory and compares the target with the Git metadata directory found during discovery. Only a matching entry selects project guidance. This supports linked worktrees and separate Git metadata directories. Bare repositories use the requested working directory. The instruction scope stays fixed when tools access files in subdirectories.

Both instruction files are optional. Each present file must be a regular UTF-8 file of at most 64 KiB. Invalid, unreadable, or oversized files fail the turn before the first model request. ahi does not silently truncate them.

The operator file can be a symbolic link, including a dotfiles-managed link. ahi resolves its target before opening it. Repository `AGENTS.md` symbolic links are refused. Opened files are checked again for type and size. macOS and Linux use the existing descriptor-relative, nonblocking, no-follow reader. Windows opens repository files without following the final reparse point.

Built-in file-write tools refuse changes to files named `AGENTS.md`, including case variants and Full Access paths. Commands have their own policy rules and are not a filesystem sandbox.

## Mode and policy remain the authority

Allowed commands come from the effective policy. There is no second command allowlist in the prompt.

- Plan supplies built-in read, Git inspection, skill-loading, and private scratch capabilities. It blocks workspace writes, program execution, and delegation.
- Trusted supplies the built-in workspace policy, including program execution.
- Full Access adds absolute host paths for the ordinary file tools, structural search, and replacement previews. Semantic lookup takes a workspace-relative project scope. Command working directories remain inside the workspace.
- Policy and named workspace modes use the applicable rules from `ahi.modes.yaml`, the legacy `ahi.tools.yaml`, or the explicit `--tools` file. Selecting Trusted bypasses workspace rules as described in [Workspace trust](WORKSPACE_TRUST.md).

The provider’s tool schemas list the callable tools. The system instructions describe their effective policy.

- The selected mode and canonical workspace path.
- Relevant host-path permissions, protected file names, and runtime exclusions.
- Command argument prefixes and working-directory prefixes.
- File path prefixes, skill and script selectors, and delegation selectors.
- Approve, ask, and deny effects, plus the matching and deny-precedence rules.

Skill selectors describe entries visible in the current catalog. Selecting a manual-only skill makes its entry visible for that turn. Missing skills have no catalog entry.

For example, a command rule can appear as:

```json
{"effect":"approve","action":"command","tools":["run_command"],"argv_prefix":["cargo","test"],"working_directory_prefix":"src"}
```

This describes a token prefix. The model can append arguments after `cargo test`, and the command must use a matching working directory. A matching deny rule still wins. A rule marked `ask` requires operator approval unless an existing scoped grant satisfies it.

Every call still passes argument validation and runtime policy evaluation. Advertising a tool does not authorize every possible argument. The summary does not turn a workspace working directory into containment for a spawned process.

The policy summary has a 32 KiB budget. If the rule list exceeds that budget, ahi omits the whole list and retains the general policy description. Runtime checks apply every rule.

Before the first send, ahi checks the serialized request size, including history, tool schemas, and JSON encoding. If the first request exceeds a byte limit, ahi replaces the optional policy details with a one-line notice that the rules were omitted and tool calls still require authorization. The shorter form retains the core instructions, mode, workspace, both instruction files, tool definitions, and tool results. If that form, including the notice, still exceeds the limit, the turn reports the size error.

## Turn snapshots and provider requests

Every mode starts with the same compiled core. The rest of the system prefix reflects the active mode, workspace, and instructions. Every tool continuation reuses the first request’s system prefix byte-for-byte. Changes to either `AGENTS.md` file take effect on the next turn.

Within a batch, ahi resolves policy and operator approvals before running any tools. Consecutive approved `read_file`, `list_dir`, `find_files` and `search_files` calls can run concurrently. The scheduler divides available CPUs among those calls and their directory scans. It finishes those reads before starting a write, command or other operation. A read after a write therefore sees the updated file. Results keep their request order and call IDs, including errors and denials.

After each tool batch, ahi records the results and serializes the next request, including the prefix, tool schemas, history, and the new results. The complete JSON body must fit the selected model’s `inputLimits.maxRequestBytes` when declared. All requests also have a 16 MiB ceiling. For example, five file reads can return 60 KiB each in one turn. If the request fits, the model receives all five results and can answer from the last one. If it exceeds either limit, ahi reports the size error before sending the continuation.

The model and the operator see different parts of a line edit. For example, deleting line 3 returns the line counts and the range `@@ -3,1 +2,0 @@` to the provider. The operator can inspect the deleted text in the local diff. A mode can therefore grant `edit_lines` on a path and require a separate approval to read its contents. For reads, the model receives numbered pages. The local transcript draws its own line numbers and retains the v0.34.0 read-record format.

For example, select Trusted while a Plan turn is running. The running turn keeps its Plan prefix and tools. Submit the next prompt in the same chat to use the Trusted prefix and tools. Selecting and confirming Full Access follows the same rule. See [workspace trust and execution modes](WORKSPACE_TRUST.md).

Chat Completions receives the combined text as its first system message. Responses receives it in `instructions`. Anthropic receives it in `system`. The core instructions occur once in each request. The provider request is rebuilt for each tool continuation with the same snapshot and the accumulated tool results.

The instruction snapshot is not appended to durable conversation history. Resuming a session loads instructions for the current workspace and execution process. Existing skill loads remain recorded tool exchanges. See [Shared skill runtime](SKILLS.md).

The running binary supplies the compiled instructions. Restart the command after a binary upgrade to load the new core instructions.

## Choosing searches and reads

One tool round starts with a provider response containing one or more calls. After ahi returns their results, the provider can answer or request another round. Four independent reads in four responses require five requests including the answer. The same reads in one response require two. The scheduler can group calls it has already received. It cannot see a call the model will request later.

The [built-in guidance](../src/system_prompt.rs) uses the tool names in the current request. Earlier guidance named tools that a restricted policy could omit. It also encouraged orientation before retrieval. The current guidance asks for independent lookups in one response and a new round only for dependent lookups. Stop when the evidence answers the question.

| Evidence needed | Native tool and example arguments | Comparable command |
| --- | --- | --- |
| Matching text and nearby lines | `search_files` `{"pattern":"parse_config\|load_config","glob":"*.rs","context_lines":2}` | `rg -C2 -g '*.rs' 'parse_config\|load_config'` |
| File names only | `find_files` `{"pattern":"*.rs"}` | `fd --glob '*.rs'` |
| Two ranges in a known file | `read_file` `{"path":"src/lib.rs","slices":[{"offset":20,"limit":11},{"offset":80,"limit":6}]}` | `sed -n '20,30p;80,85p' src/lib.rs` |
| Ranges in several known files | `read_files` `{"files":[{"path":"src/lib.rs","limit":12},{"path":"src/main.rs","limit":8}]}` | One batch with a shared 64 KiB budget |

If a search already returns the answer, skip the separate file read. If it returns a location that needs inspection, use that path and line in the next round. A page's next offset describes available data. It does not require a follow-up. [Read results](../src/tools/read_file.rs) report the lines that fit each file's budget.

Each tool has its own policy check. A grant for `read_file` does not grant `read_files`. With only `read_file` available, the model can include multiple independent calls in one response. The command examples illustrate familiar operations. Their matching rules, path access and output can differ. Native tools work in Plan without running programs or downloading binaries.

### Inspect a recorded turn

Set `session_id` to a recorded session ID. With `jq` installed, show provider attempts and each group of requested tool names without printing arguments or file contents.

```sh
ahi session show "$session_id" --json |
  jq -c 'select(.type == "provider_attempt" or .calls != null) |
    if .type == "provider_attempt" then {attempt} else {tools: [.calls[].name]} end'
```

Four names in one array indicate one group. Four separate arrays indicate four groups. Check whether a later lookup needed an earlier result before treating a sequence as waste. Retries can also add provider attempts.

### Compare plans offline

The [read strategy fixture](../.agents/skills/verify-live-harness/scripts/verify_read_strategy.py) runs the real CLI with scripted provider replies. It extracts four station codes from the returned tool output. The first comparison enables only `read_file`, `read_files` and `search_files` under the same policy.

| Scripted plan | Tool calls | Provider requests | Total request body bytes in one run |
| --- | ---: | ---: | ---: |
| One file per response | 4 | 5 | 40,450 |
| Four calls in one response | 4 | 2 | 16,027 |
| One multi-file read | 1 | 2 | 15,727 |
| One search with context | 1 | 2 | 11,539 |

The optional command comparison uses a broader policy for every plan in that group. Native search, `rg` with context and `sed` on known files each took two requests. Adding a separate `find_files` or `fd` lookup took three. Discovery was redundant because the question specified the files.

Body sizes include the repeated system prefix, schemas and accumulated results. They vary with paths and build details. The fixture measures the cost of each plan. It cannot measure live model choices, token billing or execution speed.

## Verification and troubleshooting

Build the checkout binary and run the maintained local fixture:

```sh
cargo build --locked --bin ahi
uv run --no-project --offline scripts/smoke-model-picker.py \
  --binary target/debug/ahi \
  --model-instructions-only \
  --capture-directory target/model-instruction-captures
```

The fixture uses disposable home, state, and repository directories with loopback HTTP. It checks both chat resume commands, all three provider encodings, instruction refresh, skill-independent context, real permitted effects, runtime denials, and exclusion from durable history. It does not require an external model service or personal credentials. The host must permit pseudo-terminals and local HTTP listeners.

If a turn fails while loading instructions, inspect the path and reason in the error. Replace an invalid repository link with a regular file. Correct the encoding or reduce a file to 64 KiB. A missing optional file needs no replacement. If expected instructions are absent, check the process home directory and the worktree that contains the selected workspace.

The implementation lives in [system_prompt](../src/system_prompt.rs), [instruction loading](../src/system_prompt/instructions.rs), [capability rendering](../crates/ahi-policy/src/capabilities.rs), and the [shared turn loop](../src/agent/backend/iteration.rs).
