# Model instructions and capabilities

ahi prepares one instruction snapshot for each turn. Chat and `ahi exec` use the same local runtime. A queued prompt starts a new turn and receives a new snapshot.

The request contains the compiled core instructions, a summary of the effective capabilities, operator instructions, repository instructions, and conversation history. Tools remain structured provider definitions. Loaded skills remain tool results.

## Instruction sources and precedence

| Source | Location | Use |
| --- | --- | --- |
| Core instructions | Compiled in `src/system_prompt.rs` | Define the assistant's general behavior. |
| Effective capabilities | Generated from the resolved mode policy | Explain available tools and the limits enforced by the runtime. |
| Prompt and sampling profile | `profiles.json` in the ahi configuration directory | Add optional guidance and sampling settings for a specific selection. |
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

## Prompt and sampling profiles

Place an optional `profiles.json` next to `models.json`. Use a regular UTF-8 JSON file of at most 64 KiB. Profile text goes to the model. Keep credentials and private data out of it.

```json
{
  "version": 1,
  "profiles": {
    "investigate": {
      "harness": "Batch independent file reads.",
      "model": "Check the decisive calculation before answering.",
      "task": "Trace each requested field from the selected result.",
      "sampling": { "temperature": 0.7, "top_p": 0.95, "top_k": 20 }
    },
    "review": { "task": "Report concrete regressions with file and line references." }
  },
  "bindings": [
    { "gateway": "lab", "model": "vendor/model", "origin": "exec", "task": "investigation", "profile": "investigate" },
    { "gateway": "lab", "model": "vendor/model", "origin": "tui", "task": "investigation", "profile": "investigate" },
    { "gateway": "lab", "model": "vendor/model", "origin": "tui", "mode": "Plan", "profile": "review" }
  ]
}
```

#### Select a profile

| Selection | Chat | Command line | Resolution |
|---|---|---|---|
| Named profile | `/profile review` | `--profile review` | Use that entry directly, regardless of bindings. |
| Task | `/task investigation` | `--task investigation` | Require a matching task binding for the caller, gateway, model and mode. |
| Both | `/profile review` then `/task investigation` | `--profile review --task investigation` | Use the named profile for sampling. Append the bound guidance within each layer. |
| Automatic | `/profile @auto` or `/task @auto` | Omit both flags | Use a matching unlabeled binding when available. |

Type `/profile` or `/task` and press Enter to open the picker. Use the arrow keys and Enter to apply a selection. The chat status shows an explicit selection. Each picker keeps the other selection. Either `@auto` command clears both. It applies to later turns in that chat, including after `/clear`. Switching models restores automatic selection. Starting a new process or reopening a session requires a fresh selection. Changing execution mode keeps the selection and rechecks task bindings at the next turn. Use `/thinking` for reasoning effort and `/mode` for permissions.

Both `ahi tui` and `ahi exec` accept either or both flags. Named profiles can be used without a bindings list. Profile names for direct selection and task labels are case-sensitive. Use 1 to 64 ASCII letters, digits, dots, underscores or hyphens. A binding's `task` is a label. A profile's `task` is guidance text.

```sh
ahi tui --profile review
ahi exec --model lab/vendor/model --task investigation --check
ahi exec --model lab/vendor/model --profile review --check
```

The checks validate local exec configuration without contacting the model. For a live exec turn, replace `--check` with prompt options. A turn records the explicit name as `requested_profile` and the selected label as `requested_task`. Repeat the same selection when retrying a run ID. Child sessions do not inherit it.

Bindings match the gateway, full model ID and caller exactly. Caller values are `exec`, `tui`, `serve` and `delegate`. Only `exec` and `tui` accept task labels. An optional `mode` matches the displayed label, such as `Policy`, `Plan`, `Trusted`, `Full Access` or a named mode. A mode-specific match takes precedence over a match without a mode. Automatic selection adds no fields when no binding matches. Unknown explicit choices, invalid configuration, duplicate bindings and missing profile references stop the turn before inference.

Each turn resolves its selections once for all tool rounds. A shared profile contributes guidance once. The optional harness, model and task text appears in that order after built-in guidance and before operator and repository instructions. Prompt content cannot select a profile or grant permissions. To disable an automatic profile, remove its binding before the next turn.

Use sampling only with Chat Completions providers that accept the selected fields. The permitted ranges are 0 through 2 for temperature, greater than 0 through 1 for top-p, and integers 1 through 256 for top-k. Omit any field to leave it to the provider. Omit the sampling object for other protocols. Version 1 profiles leave `--thinking`, token budgets and policy checks unchanged.

Run `ahi exec --check --model lab/vendor/model` to check the local configuration for the exec caller without sending a request. This cannot confirm which sampling fields the server supports.

### Task and function presets

Version 2 accepts the version 1 bindings and adds named tasks, functions and model-specific settings. The example uses illustrative names and a test budget. Choose a gateway that accepts the Chat Completions `thinking_budget` extension.

```json
{
  "version": 2,
  "profiles": {
    "balanced": {
      "thinking": "low",
      "sampling": {"temperature": 0.7, "top_k": 20, "top_p": 0.95}
    }
  },
  "tasks": {
    "network": {
      "profile": "balanced",
      "guidance": "Compare normalized quantities.",
      "functions": ["capacity"]
    }
  },
  "functions": {
    "capacity": {
      "reads": ["report.json"],
      "guidance": "Use the supplied capacity report for this circuit."
    }
  },
  "optimizations": [
    {
      "gateway": "lab",
      "model": "DeepSeek-V4.1-Flash-1214",
      "task": "network",
      "function": "capacity",
      "thinking_budget": 448
    }
  ]
}
```

```sh
ahi gateway list
ahi model list --json
ahi profile list
ahi task list
ahi function list --task network --json
ahi exec --model lab/DeepSeek-V4.1-Flash-1214 --task network --function capacity --explain-config
ahi tui --task network --function capacity
```

Discovery uses local configuration and the curated registry. The gateway list includes built-in providers. Lists print sorted IDs, one per line. Use `--json` for a JSON array. The task list includes caller-specific bindings. Validate the chosen model and caller before running. An explanation prints JSON without submitting a turn or executing tools. It shows the selected profile, thinking source, Chat Completions effort, budget, sampling, matching rule count, reads, skills and script path. It omits credentials, instruction text and script arguments. It cannot verify provider support or tool permission.

A task declares the functions it accepts. Select a task before choosing a function. In chat, use `/function` for the picker or `/function capacity` to select directly. Changing the task clears the function. Changing the profile retains the task and function. Use `/function @auto` to clear just the function. The other two reset commands clear all selections. A run ID retry must keep the same function.

The task, function and matching optimizations apply in that order. Each optimization requires an exact model ID and task. Omit the gateway to match that model on every gateway. Within task rules and then function rules, gateway-specific settings apply last. Duplicate selectors and tasks that collide with older task bindings fail validation. The last specified profile supplies the base guidance and sampling. An explicit `--profile` selects the base instead. Layers append guidance and contribute reads and skills in order. A later layer overrides earlier thinking and budget defaults unless the explicit profile sets that field. In exec, `--thinking` takes priority. Chat keeps a nondefault interactive thinking level. A positive `thinking_budget` applies to each model request. It does not change the total output limit. Omit it for providers without this extension.

Use `guidance` for inline instructions. Use `instructions` for a UTF-8 file under the configuration directory. Use `skills` for scoped skill IDs and `reads` for workspace-relative file paths. The normal skill and read policies apply. A function can also request a workspace executable. For example, replace the capacity function object with the following object.

```json
{
  "script": "scripts/capacity",
  "args": ["--json"],
  "evidence": "preload",
  "output": "json"
}
```

The function requests `run_command` with argv `["./scripts/capacity", "--json"]` before inference. Use only trusted workspaces and reviewed executables. The active execution mode and command rules determine approval. No shell interprets arguments. A denial, nonzero exit, truncated stream or invalid JSON stdout stops inference. Command execution can have effects even if output validation fails. The result is evidence for the model. It grants no new permissions.

#### Validated direct results

For a fixed request with a trusted local implementation, add a `direct` object to the function. Keep `script`, `args`, `evidence: preload` and `output: json`. Set the following fields.

| Field | Meaning |
|---|---|
| `prompt` | Exact operator message for this function, including whitespace |
| `interpret` | Optional array of up to 32 distinct, nonblank operator messages for hybrid execution. Exclude the direct prompt. |
| `sha256` | SHA-256 digest of the reviewed executable, as 64 hexadecimal digits |
| `items` | Required number of result strings, from 1 to 256 |
| `inputs` | Optional map of workspace-relative dependency paths to SHA-256 digests, up to 32 files |

Ahi checks the prompt, executable and pinned inputs before execution. Use reviewed workspaces and pin every relevant dependency. Each pinned file must resolve inside the workspace and fit within 1 MiB. Files are checked again after execution. These checks do not isolate the process or prevent a concurrent file replacement. Use an appropriate execution environment.

Ahi appends a fresh invocation ID to the configured arguments. The executable must print one JSON object with `nonce` set to that last argument and `result` set to an array of nonblank strings. Each string must fit within 1024 bytes and contain no control characters. No extra keys are accepted. For a two-field function a Python executable can finish with the following statement.

```python
print(json.dumps({"nonce": sys.argv[-1], "result": [circuit_id, utilization]}))
```

Ahi returns the array as JSON and records `function_execution` as `direct`. The configured model remains required for fallback. No inference request is sent on a direct success. The executable is responsible for semantic correctness. A matching invocation ID and valid shape cannot establish the truth of the result.

#### Hybrid execution

Set `"prompt": "Show circuit utilization"` and `"interpret": ["Explain circuit utilization"]` in the same direct contract. With the task and function selected, the first message returns the array locally. The second runs the same pinned command and asks the configured model to explain the array. Ahi records `function_execution` as `hybrid` on success.

Ahi compares the latest operator message exactly before preloading evidence. The router does not classify paraphrases, parse model tokens or derive command arguments from the message. Omit `interpret` to leave hybrid execution off.

For the current inference request Ahi replaces the script exchange with a `validated_report` tool result containing only the array. It disables further tool execution for this turn. The model also receives normal conversation context and any separately configured reads or skills. The session retains the original command and result. Treat both session history and report data as sensitive. Validation covers the function output only. Model interpretation can still be wrong.

#### Fallback

A prompt or file mismatch skips execution. An invalid envelope or changed dependency after execution also selects model fallback. The current fallback request excludes the rejected script exchange and disables `run_command`. Configure ordinary reads for any evidence the model needs. The local audit and session still record the command. Inspect `function_execution` for `model_fallback`. Policy denial, launch failure, nonzero exit and cancellation stop the turn. Repeating a recorded run ID returns the recorded result.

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

## Thinking levels and gateway defaults

Select a model in chat and type `/thinking low` to save low for that gateway and model. Switch to another model and choose its level independently. Type `/thinking` to see the current setting. Use `/thinking default` to follow the server setting. A server can enable reasoning by default.

Fresh chat and `ahi exec` sessions use the [local preference](../src/agent/thinking.rs) for the selected model. Switching models in chat loads the destination model's preference. A resumed session keeps its recorded level. An explicit `--thinking` overrides either setting for one execution. For example, `ahi exec --model lab/example-model --thinking default -p "Summarize the project"` follows the server for that turn and preserves the saved preference.

The selector writes `thinking.json` in the state directory. Keys include the gateway and the entire model ID. The following example selects low on one gateway and off on another.

```json
{
  "lab/example-model": "low",
  "other/example-model": "off"
}
```

Missing keys use `default`. Until the first per-model save, chat still reads the older `thinking` file. Exec ignores that legacy file. An unreadable preference file or unsupported saved level produces a notice and uses `default` for the new session. Repair malformed JSON before saving. If a save reports an existing `thinking.json.tmp`, check for an active writer and inspect the temporary file before moving it aside.

For Chat Completions, a qualified model entry supplies both capability flags and a `reasoningEffort` profile. Here is an example of a recipe with thinking enabled by default.

```json
{
  "id": "example-model",
  "reasoning": true,
  "compat": {"supportsReasoningEffort": true},
  "reasoningEffort": {
    "default": "high",
    "levels": {"none": "none", "minimal": "low", "low": "low", "medium": "high", "high": "high", "max": "max"}
  }
}
```

| Selection | Chat Completions field for this profile |
| --- | --- |
| `default` | Omit `reasoning_effort`. This recipe uses high. |
| `off` | Send `none`. |
| `minimal` or `low` | Send `low`. |
| `medium` or `high` | Send `high`. |
| `max` | Send `max`. |

For this profile, **Shift+Tab** and **Ctrl+T** cycle through `default (high)`, `off`, `low`, `high` and `max`. Type `/thinking ` with a trailing space to see the same choices. Default stays separate because an omitted field follows the server after a recipe change. An explicit high selection continues to request high.

The [chat selector](../src/chat/thinking.rs) accepts typed aliases. For example, `/thinking medium` displays `medium (high)`. The next cycle moves to max. An unsupported command leaves the saved preference intact. Reopen `/model` and select the model again to refresh the displayed profile after a local configuration change. If the current session's level is unavailable, choose `/thinking default` or a supported level.

When comparing clients, distinguish startup preferences from provider defaults. [Pi's model configuration](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/models-configuration.md) uses `thinkingLevelMap`. Pi's off key needs the value `none` to disable thinking on this recipe. A clean Pi profile can start at medium and send high through the alias. Compare the fields sent on each request before interpreting differences in latency or tool use.

The [metadata resolver](../src/harness/metadata.rs) validates every mapping. A canonical value maps to itself. None cannot map to or from an enabled level. The profile replaces an older profile as one unit. Unsupported selections on a qualified profile fail before inference. Inspect a selection with `ahi exec --check --model lab/example-model --thinking off`. This validates the local configuration without testing the server.

For compatibility, an unprofiled model still omits the field for off. Only a profile with explicit `none` support guarantees a disable request. Older models with both flags enabled retain the previous minimal through high behavior. Max requires profile support. Other protocols retain their existing reasoning controls. A previously saved off selection starts sending none when the model gains a qualified profile. Choose default to retain the omission behavior.

Associate a profile with the deployed model ID, launch options, engine revision and chat template. Verify the default with an omitted field. Test each explicit value against the same synthetic message, with tools enabled. Recheck the profile after changing the recipe. For loop investigations, measure the field on every request, rotate level order and compare variation across repetitions. Aliases that resolve to the same setting cannot demonstrate an effort effect.

## Choosing searches and reads

One tool round starts with a provider response containing one or more calls. After ahi returns their results, the provider can answer or request another round. Four independent reads in four responses require five requests including the answer. The same reads in one response require two. The scheduler can group calls it has already received. It cannot see a call the model will request later.

The [built-in guidance](../src/system_prompt.rs) uses the tool names in the current request. For a content lookup, start with `search_files` when available. Use a glob to narrow the search to the relevant files. For a small unfamiliar project, `list_dir` with depth 2 can show the top level and its immediate children in one call. The default depth remains 1. Request independent lookups in one response.

For a lookup, stop when the results support every requested fact. For a behavior question, follow the input to the output. For example, a search can find both a default timeout and a job override. To report the effective timeout, check the merge order and any unit conversion. If that logic is already visible, apply it directly. If a branch is missing or truncated, retrieve that part. Finding a value in a file does not establish that the program selects it.

Honor the requested answer format and ordering. An answer-only request for a JSON array should produce just the array. A request to change code or verify behavior still requires the requested work. The runtime does not infer completeness, suppress calls or rewrite the model's answer.

| Evidence needed | Native tool and example arguments | Comparable command |
| --- | --- | --- |
| Matching text and nearby lines | `search_files` `{"pattern":"parse_config\|load_config","glob":"*.rs","context_lines":2}` | `rg -C2 -g '*.rs' 'parse_config\|load_config'` |
| File names only | `find_files` `{"pattern":"*.rs"}` | `fd --glob '*.rs'` |
| Two ranges in a known file | `read_file` `{"path":"src/lib.rs","slices":[{"offset":20,"limit":11},{"offset":80,"limit":6}]}` | `sed -n '20,30p;80,85p' src/lib.rs` |

When the answer may be near a match, the model guidance recommends `context_lines: 2` on the first search. This returns up to two lines before and after each match. The tool still defaults to zero for callers that omit the option. Omit context for counts and broad inventories. Narrow by glob when adjacent lines would add unrelated text.

For example, to locate station codes across production configuration files, one `search_files` call can retrieve the section headers and adjacent values.

```json
{"path":"records","glob":"production.ini","pattern":"[station]","literal":true,"context_lines":2}
```

If a search answers the question, skip the separate file read. If a match needs inspection, use its path and line number. For several independent ranges in different files, send one `read_file` call per file in the same response. Each call retains its own policy check and output budget. Native tools work in Plan without running programs or downloading binaries.

**Policy migration.** ahi omits `read_files` from the model schemas and rejects new calls even if a legacy policy grants it. Old recordings remain readable. To enable individual reads, explicitly grant `read_file` on the intended paths. Review any `read_files` deny rules before granting individual reads. No permissions transfer automatically.

[Read results](../src/tools/read_file.rs) retain the `[lines a-b of N]` header. Ordinary pages no longer suggest the next offset. The [tool loop](../src/agent/backend/tool_loop.rs) remembers the last line returned for each file in the preceding round. A consecutive page can suggest `search_files` when it starts at that line plus one, the file exceeds 250 lines, more lines remain and the suggestion fits the byte budget. This check skips slices and requires search to be available. It never blocks a read or runs a search itself. It cannot tell whether a result answers the question.

### Replay of earlier reads

The [context manager](../src/agent/backend/protocol/replay/manager.rs) owns
a provider view for one turn. It counts the UTF-8 bytes of paired tool
results. Its preparation budget is 64 KiB or the model's smaller
`inputLimits.maxRequestBytes`. This is a scheduling threshold. Exact
serialized request limits still apply, including instructions, schemas,
native replay and escaping. Neither byte count estimates model tokens.

At 70% of that budget, a local worker looks for duplicate results. The
foreground continues. At the next request boundary, ahi applies a ready
plan to its snapshot positions and keeps subsequent messages. At the
budget, ahi waits for pending work and checks cancellation and the turn
deadline. A batch that jumps over the threshold gets a synchronous pass.
Only the turn owns the worker's receiver. Replacing the prefix, retrying
a rejected request or ending the turn discards the pending plan. A worker
failure leaves the original messages available.

For results of at least 1 KiB, identical successful `search_files`,
`list_dir` and `find_files` calls in later batches can reference the
first full result. Matching requires the same tool, arguments and output.
A repeated `read_file` keeps the newest copy. The comparison excludes
only hints that ahi appended to the provider view. Above 64 KiB the
existing supersession rules also apply, including later edits to a file.
Some replacements can change a previously sent prefix. All calls still
execute under policy. Recorded sessions retain the original results.

If serialization exceeds the request limit, ahi can drop optional hints
and try exact duplicate removal even below the preparation threshold.
An oversized request with no further reduction fails before transmission.
There is no summarization request or additional model charge for preparation.
See [offline measurements](RETRIEVAL_MODES.md#prepare-a-context-view-while-work-continues)
and [reported cache usage](STORAGE_FIRST_RUNTIME.md#measure-input-cache-reuse).

### Repeated retrieval in one turn

The [runtime](../src/agent/backend/iteration/retrieval.rs) compares successful retrieval results after execution. It compares source lines by path, line number and text. For example, a search that returns lines 8–12 can cover a later read of lines 9–11. A read that also returns a new line 13 gets no advisory. Directory listings, file discovery and unrecognized output require the same tool, arguments and result.

If the entire round repeats earlier evidence, the next provider request carries a short advisory on the last tool result. The model can answer or continue investigating. Every call still goes through policy and executes if approved. Events and session records retain the original results. A hint that exceeds the result limit is omitted. Sent hints stay in their original positions for the rest of the turn. This keeps earlier messages stable for provider prefix caching. If the request exceeds its byte limit, ahi removes the newest unsent hint first. If necessary, it drops prior hints together and checks the size again before transmission. The next turn starts from recorded evidence without these hints.

History starts empty each turn. Errors, denials and calls outside these four tools clear it. The runtime discards the set at 32,768 fingerprints to bound memory. Fingerprints can miss equivalent output or collide. A repeated result can still matter, for example when checking whether a file changed. The advisory neither establishes completeness nor imposes a round limit.

### Inspect a recorded turn

Set `session_id` to a recorded session ID. With `jq` installed, show provider attempts and each group of requested tool names without printing arguments or file contents.

```sh
ahi session show "$session_id" --json |
  jq -c 'select(.type == "provider_attempt" or .calls != null) |
    if .type == "provider_attempt" then {attempt} else {tools: [.calls[].name]} end'
```

Four names in one array indicate one group. Four separate arrays indicate four groups. Check whether a later lookup needed an earlier result before treating a sequence as waste. Retries can also add provider attempts.

To evaluate stopping behavior, identify the first tool round that supplied all requested values. Count further tool rounds separately from the final answer. In one eight-turn comparison on the station-code tasks, the stronger guidance left all answers correct. GLM finished discovery in one tool round, while DeepSeek retrieved all four codes in its first discovery round and still made five more rounds. This single comparison did not establish a reliable improvement.

### Compare plans offline

The [read strategy fixture](../.agents/skills/verify-live-harness/scripts/verify_read_strategy.py) runs the real CLI with scripted provider replies. It extracts four station codes from the returned tool output. The first comparison exposes `read_file` and `search_files` under the same policy. The fixture also checks rejection of a direct `read_files` call and the conditions for pagination advice.

| Scripted plan | Tool calls | Provider requests | Total request body bytes in one run |
| --- | ---: | ---: | ---: |
| One file per response | 4 | 5 | 34,470 |
| Four calls in one response | 4 | 2 | 13,635 |
| One search with context | 1 | 2 | 9,147 |

The optional command comparison uses a broader policy for every plan in that group. Native search, `rg` with context and `sed` on known files each took two requests. Adding a separate `find_files` or `fd` lookup took three. Discovery was redundant because the question specified the files.

Body sizes include the repeated system prefix, schemas and accumulated results. They vary with paths and build details. The fixture measures the cost of each plan. It cannot measure live model choices, token billing or execution speed.

### Live comparison on GLM-5.3-Flash-EXL3-fast

Four `ahi exec` turns compared commit `7982118` with the search guidance and removal of `read_files`. Each pair used the same prompt, hidden codes, files and policy in separate sessions. Neither prompt specified a tool. The known-file task named four short files. The discovery task placed the codes beyond line 250 in four 600-line production files alongside examples.

| Task | Build | Calls by round | Provider requests | Request body bytes | Elapsed |
| --- | --- | --- | ---: | ---: | ---: |
| Known files | Before | Search with unsupported `multiline` argument and one batch read | 2 | 16,007 | 2.44 s |
| Known files | After | Search with three lines of context | 2 | 10,084 | 1.52 s |
| Discovery | Before | Find and search, then one batch read | 3 | 25,865 | 3.71 s |
| Discovery | After | Search and list, then four 12-line reads together | 3 | 22,228 | 3.30 s |

All four answers contained the correct codes in order. Neither build paged through files in this run. The revised build used search in the first round of both tasks. An earlier run of the same baseline paged through all four production files. Elapsed times include the local relay and gateway. One observation per task and build cannot establish a change in loop frequency or typical latency.

## Verification and troubleshooting

Run `just eval-offline /absolute/path/to/saved/ahi` with a baseline binary that sends the core prompt. This compares both binaries with profiles disabled. The loopback fixture requires identical system messages on corresponding rounds. Use a separate baseline executable outside the development build directory.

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
