# Shared skill runtime

Skills are bounded instructions and supporting text, not permission grants.
Chat and `ahi exec` (including `--headless`) use the same local runtime for
discovery and loading.

## Prefer agent-friendly CLIs over long procedural skills

Keep skills short and focused on **judgment, routing, and human-authorization
context** (when to reach for a workflow, tradeoffs, and what needs operator
review). Move procedural flags, input validation, `--dry-run` previews, and
structured output shaping into self-describing CLIs invoked via `run_command`
under `tool_policy`:

- Use `cli_tools` or loadable `cli_packs` in `ahi.modes.yaml` (see
  [examples/modes/cli-tools.yaml](../examples/modes/cli-tools.yaml),
  [examples/modes/cli-inspect.yaml](../examples/modes/cli-inspect.yaml), and
  [examples/clis/README.md](../examples/clis/README.md)) to approve
  exact-argv `--help` / `--version` introspection and read-only subcommands
  while keeping mutating subcommands behind `ask` and destructive ones behind
  `deny`. Loadable CLI pack manifests live under `<config>/clis/<name>.yaml`
  (`operator/<name>`) and `<workspace>/.ahi/clis/<name>.yaml` (`repo/<name>`),
  never grant permissions until referenced in a mode's `cli_packs:`, and may
  only be narrowed (`read_only_only`, `working_dirs`, `extra_deny`). Add an
  optional single-line `summary:` to each CLI entry so the model knows when to
  reach for custom CLIs without a wrapper skill.
- `run_command`'s tool description automatically surfaces a concise,
  policy-derived catalog of approved local and active SSH CLIs (with their
  summaries and allowed/ask subcommand prefixes), so the model does not need a
  skill file just to learn which CLIs exist. `ahi doctor` and `ahi tools list`
  print the same CLI summary for operators.
- For deterministic workflows that always start with a specific CLI invocation,
  pair `cli_tools` with a task `command` in `profiles.json` (`direct`,
  `single_shot`, or `agent` preloading `--help`).
- Compare skill-heavy vs. `cli_tools` payload size, round count, and
  fail-closed boundaries offline with `just eval-cli-tools`
  ([scripts/eval-cli-tools.py](../scripts/eval-cli-tools.py)).
- See [CLI_TOOL_INTERFACE.md](CLI_TOOL_INTERFACE.md) for the out-of-repo
  `ahi-tool` Interface v1 contract (`--ahi-manifest`, `ahi tools pack install`,
  `expose: command | tools`, and `AHI_TOOL_PROTOCOL=1` `envelope_v1`) and the
  [Agent-Friendly CLI Checklist](PACKAGE_AUTHORING_GUIDE.md#agent-friendly-cli-checklist)
  for the baseline CLI ergonomics contract (`--help`, `--dry-run`, no-TTY,
  bounded output, actionable errors).

## Compare harness changes

Use [hill-climb-harness](../.agents/skills/hill-climb-harness/SKILL.md) to
evaluate a prompt, tool or request change. Select the skill in the session
that plans and grades the experiment. Keep it out of the measured sessions
so its instructions do not affect the result.

For example, ask whether search context reduces follow-up reads without
losing evidence. The [offline retrieval check](MODEL_CONTEXT.md#compare-plans-offline)
measures the cost of scripted tool sequences. It cannot tell which sequence a
model would choose. To measure that behavior, compare repeated, authorized
turns with the same task and effective settings. Keep clean client startup
results separate from matched comparisons.

## Discovery and metadata

ahi discovers `<worktree>/.agents/skills/<name>/SKILL.md` and
`<user home>/.agents/skills/<name>/SKILL.md`. The OS resolves the home directory;
ahi configuration/state overrides do not relocate it. Ahi keeps both definitions
when names collide: `repo/review` and `operator/review` are distinct IDs. The
picker puts repository skills first on an equal match. `ahi doctor` lists
both roots. The repository root is the same worktree that supplies `AGENTS.md`.
For example, starting in `project/src` loads repository skills from
`project/.agents/skills` when `project` is the Git worktree. Outside Git, the
working directory supplies the repository root. The policy lookup and command
working directory still start at the session's working directory. An
operator-installed skill directory entry may link to a dotfiles checkout; ahi
resolves the target before reading its files. Repository skill entries, skill
files, and referenced paths cannot be symlinks.

Each root contributes up to 64 valid skills in name order. Rejected entries
leave room for later skills. Discovery validates the bounded instruction body
and declared references once and keeps their text for that catalog. Loading
one during the turn uses those validated bytes. The next turn discovers
changes. Undeclared supporting files are checked and opened on demand.
Only the catalog metadata is advertised before a load.

```yaml
---
name: review
description: >-
  Review changes for correctness and maintainability. Use before submitting a PR.
license: MIT
compatibility: Requires Rust and Cargo
metadata:
  author: example
  version: "1"
disable-model-invocation: false
---

Read `references/checklist.md` before reviewing the changes.
```

- `name` and a nonempty `description` are required. The name must match the
  directory and satisfy ahi's existing 1–64-character name rules (ASCII letters,
  digits, hyphens, underscores, and dots).
- Descriptions may contain up to 1024 Unicode characters, including multiline
  YAML strings. They are normalized to one line in the model-facing catalog.
- `disable-model-invocation: true` marks a skill manual-only.
- `license`, `compatibility`, `metadata`, `allowed-tools`, and unknown extension
  keys are accepted and retained as informational YAML values. `ahi doctor`
  lists their keys, not their values. **`allowed-tools` never grants permission.**
- Legacy ahi fields `when`, `references`, and `version` remain accepted.
  `when` and optional declared references augment the catalog. `version` is
  informational. References are optional; supporting paths need not be listed
  in frontmatter. Listed references are validated at discovery.
- Malformed YAML, duplicate keys, unsafe YAML constructs, missing required
  fields, invalid names, symlinks, and oversized files are still rejected.

The `load_skill` tool description advertises approved automatic skills with
scoped ID, description, and optional routing hints and relative references.
Manual-only skills are visible to the operator but omitted from this automatic
catalog. A guessed automatic call cannot load a manual-only skill.

## Explicit invocation

In the TUI, a typed `$` opens the picker. Search by name or qualified ID;
**Tab** cycles **Both → Repo → Operator**, **↑/↓** selects a row, and **Enter**
inserts a selected reference without sending. The draft status lists selected
IDs. Editing through a selected reference removes the selection. **Esc** leaves
the query as ordinary text. Bracketed paste inserts text without opening the
picker; neither pasted nor manually typed `$` text requests a skill on submission.

Use repeatable `--skill` flags in `ahi exec`, including in headless mode:

```sh
ahi exec --model local/model --skill repo/review -p 'Review this use of $PATH'
```

The [local runtime](../src/agent/runtime/admission.rs) receives ordered skill
IDs separately from the prompt. A retry with the same session and `--run-id`
must preserve both the prompt and the ordered selection list. The prompt
digest still hashes only the prompt.

The [turn loop](../src/agent/backend/iteration.rs) prepares the first model request in four steps.

1. Deduplicates the turn's explicit IDs in order. It does not scan the prompt,
   history, assistant text, or tool output for selections.
2. Runs each `load_skill` call with the usual policy, approval, cancellation,
   and per-file size checks.
3. Records the calls and results as a normal, replayable tool exchange. The
   original user prompt remains unchanged, including its digest in headless runs.
4. Sends the resulting instructions to the model as tool results. Each result
   identifies the scoped skill and accepts supporting paths relative to it.

This is deterministic loading, not an instruction asking the model to decide
whether to load the skill. Duplicate references load the body only once per
turn. Explicitly selected manual-only skills become available for subsequent
supporting-file calls during that turn. They are not automatically re-enabled
by their presence in history on later turns.

A failed, denied, or cancelled explicit load prevents inference. All successful
loads count toward the size of the first provider request. If that request
exceeds a byte limit even with the compact prefix, ahi reports the size error
before sending it. See [Model context](MODEL_CONTEXT.md#turn-snapshots-and-provider-requests).
Headless execution
denies an `ask: true` load when no operator is attending; explicit syntax does
not bypass approvals. Automatic loads retain normal tool-loop error behavior.

## Supporting files and permissions

After loading a skill, the model can read a supporting file with:

```json
{"name": "repo/review", "file": "references/checklist.md"}
```

Paths are relative to that skill's directory, not the workspace. `references/`,
`scripts/`, and `assets/` text files can be read without frontmatter declarations.
Reading a script never executes it; executing it still requires a separate
command approval. Omit `file` to read the instruction body without frontmatter.

Reads require regular UTF-8 files and enforce a 32 KiB limit, including a bounded
read if the file grows. Absolute paths, parent traversal, backslashes, drive/ADS
syntax, and symbolic links are refused. macOS/Linux also enforce no-follow
component opens through directory descriptors; other platforms use checked
pathname opens. These checks are not a sandbox.

An `action: skill` rule must match the scoped ID, for example
`match: {skill: repo/review}`. A bare name is a configuration error; an approval
for `repo/review` cannot authorize `operator/review`, or vice versa. `repo` is
relative to the turn's workspace, not a pin to a particular repository or revision.
Approval authorizes reading the instructions and bounded supporting files in that
skill's directory, not other tools. To opt in to every current and future
operator skill, choose the `operator-skills` preset in `ahi tools init`, or add
this rule to a policy you control:

```yaml
- id: operator-skills
  action: skill
  match: {skill: "operator/*"}
  effect: approve
```

That opt-in applies to a custom policy. Built-in Read-only and Read-write
already make both skill scopes available. The rule matches the turn runner's OS-resolved home, not
repository skills. Exact deny rules still win; add `ask: true` to require
approval before loading. Reading `scripts/` files does not authorize execution. The audit log records the scoped ID, source,
file, size, and content hash, not the instruction text. Session tool results retain
the content for replay.

## Executing bundled scripts (Unix)

To allow commands independently of skill reads, opt into `action: skill_command`.
For example, this checkout's `ahi.tools.yaml` approves both scopes:

```yaml
- id: operator-skill-scripts
  action: skill_command
  match: {skill: "operator/*", script: "scripts/**"}
  effect: approve
- id: repo-skill-scripts
  action: skill_command
  match: {skill: "repo/*", script: "scripts/**"}
  effect: approve
```

On Unix, the first request's `run_command` description lists runnable scripts by
scoped skill ID and exact relative path. The entry includes a working directory
or argument prefix when the rule requires one. A script can run on the first
tool call under its own `skill_command` rule. Reading the skill instructions
requires its separate `skill` rule. Discovery skips non-executable files,
files without a shebang, and symbolic links. Dispatch checks the selected
file again. Other platforms omit bundled script execution from discovery.
For narrower authorization, use an exact scoped ID and script path,
add an argument prefix (`match.argv`), or set
`ask: true`. The tool call supplies an exact target, never a wildcard:

```json
{"skill": "repo/review", "script": "scripts/check.sh", "args": ["--staged"]}
```

`run_command` resolves the script relative to the selected skill; the command
runs in the workspace (or its `path` subdirectory), not the skill directory.
Scripts need an executable bit and a shebang. Symlinks and traversal are
refused. These are pathname checks, not a sandbox or a content pin: changing a
script changes what will run. Output caps, timeouts, cancellation, environment
scrubbing and command auditing use the ordinary command runner. No shell is
inferred from a filename. These opt-ins do not change the default policy or
the read-only `operator-skills` preset.

Skills remain separate from automatic [operator and repository `AGENTS.md` instruction loading](MODEL_CONTEXT.md). Neither instruction source grants tool permissions. Policy-mode approval remains required.
