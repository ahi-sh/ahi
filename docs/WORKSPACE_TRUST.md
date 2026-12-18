# Workspace trust and execution modes

New workspaces start in **Plan**. A workspace policy takes precedence at startup; without a policy, remembered trust selects **Trusted**. Trust is keyed to the canonical directory outside the checkout in `<state>/workspace-trust/`; it covers future contents, not just the current revision.

| Built-in mode | What the model can do |
| --- | --- |
| Plan | Read/search workspace files, load skill instructions, inspect Git, and read/write a temporary draft. No workspace writes, host commands, script execution or delegation. |
| Trusted | Use ordinary tools, host commands, local children and bundled scripts without routine approvals. This bypasses workspace rules but keeps built-in protected paths and tool limits. It is not a sandbox. |
| Full Access | Everything Trusted allows. The ordinary file tools (`read_file`, `list_dir`, `find_files`, `search_files`, `edit_file`, `edit_lines`, `write_file`) also accept an absolute host path. Code search and replacement previews can use an absolute search directory. Chosen only from `/mode` and confirmed with **f** each process; see below. |

In chat, the seven file tools resolve relative paths from the directory where the operator launched ahi. For example, launch in `/work/project/component` inside the Git worktree `/work/project`. In both Trusted and Full Access, `src/input.txt` selects `/work/project/component/src/input.txt`. Repo skill discovery can find skills at the worktree root without changing this base directory.

Full Access also accepts `/work/project/README.md` in the parent directory and `/work/project/sibling/notes.txt` in a sibling directory. Select Trusted again in `/mode` to refuse those absolute paths on the next turn. Relative paths still select the same files. Both modes reject `..` in a file-tool path.

## Full Access

Full Access is a built-in mode, not a workspace policy and not a stronger form of trust. It is never the startup default, never remembered on disk, never reachable with Alt+M, and `ahi.modes.yaml` cannot declare a mode named `full-access`. Selecting it in `/mode` opens a confirmation even when the workspace is already trusted; **f** selects it for the next turn of this process and **Esc** cancels. One Alt+M leaves it for Plan. Reopening chat starts from Plan, Trusted or the policy as usual.

The file tools keep their contract and gain one anchor. A `path` that is absolute (`/Users/me/notes/todo.md`; `C:/work/notes.md` on Windows) is normalized lexically like a relative one: no `..`, no control or invisible characters, duplicate separators collapsed. Nothing on disk is consulted before the turn's rules approve the call. At execution the canonical path must equal the spelling exactly, so a symbolic link in any component, or a case variant, is refused; on macOS write `/private/tmp`, not `/tmp`. On macOS and Linux reads open each component below `/` with `O_NOFOLLOW`, as inside the workspace. Writes stay atomic and never follow a link. ahi's own configuration, data, state and cache directories are refused by absolute path too, and the protected names (`ahi.modes.yaml`, `ahi.tools.yaml`, `ahi.hooks.yaml`, `ahi.dev.yaml`, `.pre-commit-config.yaml`, `.gitignore`, anything under `.git`) plus any `.agents/skills` or `.ahi/skills` directory, including the operator skill root under the home directory, are never written. `find_files` and `search_files` keep their `.gitignore` handling, entry caps, read budgets and output caps when rooted at a host directory; results are absolute paths. `run_command` still takes a workspace-relative working directory, and `git_inspect` and `plan_scratch` take no host path at all. Relative paths behave exactly as in Trusted.

Host paths refer to the machine running ahi. Local children do not inherit Full Access. Trusted commands already run with the runner account’s access. Neither mode is a sandbox. Tool requests and file contents may be sent to the selected provider and recorded in session history.

`git_inspect` takes an operation, not a command: `status`, `diff` (optional `staged`) or `log` (first parent from HEAD, optional `count` 1–50). `path` is an optional literal workspace-relative path. These operations use libgit2, not a shell or arbitrary git arguments. Git history can disclose deleted material. `plan_scratch` reads or replaces one private temporary draft (64 KiB) per live session under the OS temporary directory. It accepts no filename. Switching modes never applies a draft. Temporary storage is not a durable plan, and tool requests/results may still appear in session history.

## Switching

`/mode` searches the built-in choices and available workspace policies; Alt+M cycles without losing the input draft and never enters Full Access. Selecting Trusted without remembered trust opens a prompt: **t** trusts the workspace, **r** selects Plan, and **Esc** cancels. Selecting Full Access always opens its own prompt: **f** confirms for this process, **Esc** cancels. `/mode revoke` forgets trust and selects Plan. A change during a turn is queued: cancel that turn separately to stop active work. Denied operations are not retried automatically.

## Workspace policies

**A workspace policy is an authorization source, not a request for trust.** Its default named mode can allow commands on first launch without the Trusted prompt. Review a checkout’s `ahi.modes.yaml` (or legacy policy) before opening chat there, or supply an operator-controlled `--tools` file. The trust prompt governs bypassing that policy, not actions the policy already approves.

A version 2 `ahi.modes.yaml` declares a `default_mode` (`plan` or a named mode) and optionally a `modes` mapping. Workspace policies cannot redefine `trusted` or `full-access`. Named modes can `allow`, `ask` or `deny` operations; unlisted actions are denied. Include `git_inspect` or `plan_scratch` in a named mode's tool grants only when appropriate. Use a `files` match for individual supported workspace file operations; `write_files: true` covers edit and write. See [scoped development](../examples/modes/scoped-development.yaml) for a complete example.

Command groups match a listed program or argv token prefix plus any specified `working_dirs`. These select the launch directory, not filesystem confinement. Skill scripts and worker delegation have separate permissions. Invalid policies fail closed. Version 1 policies continue to work, including under `ahi.tools.yaml`; do not leave both filenames present.

## Local turns and child sessions

The [local runtime](../src/agent/runtime/admission.rs) resolves the workspace and policy at admission. A running turn keeps that snapshot. On resume, the next prompt uses the current policy. `ahi exec` uses policy mode and does not inherit remembered chat trust. `--headless` denies calls that require an operator.

The [delegate policy example](../examples/tools/delegate.yaml) permits a recorded parent to request a child with `local_profile: workspace` after approval. The parent waits while the child runs in the same workspace with its own session. The [child admission checks](../src/agent/runtime/children.rs) verify the active parent, current policy and prior task ownership on follow-up. A revoked grant or changed policy stops child admission. A child cannot delegate again. Calls that need human approval are denied.

Run `cargo build --locked` and `uv run --no-project --offline scripts/smoke-model-picker.py --workspace-modes-only` for the launch directory and mode checks. Use `--local-runtime-only` for policy revocation on resume, writer conflicts and command cancellation.

## Read-only mode examples

Compare [three retrieval modes](RETRIEVAL_MODES.md) for known files, content search and directory discovery. The offline experiment measures the request size for each mode.
