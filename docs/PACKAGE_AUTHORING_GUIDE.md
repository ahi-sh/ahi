# Domain Tool & Workflow Package Authoring Guide

This guide defines **when** to add a new workspace crate or tool to `ahi`, the **invariants enforced automatically** by the compiler and CI, and the **step-by-step recipe** for adding a new domain package cleanly.

---

## 1. Decision Rule: Core Builtin vs. Standalone Loadable CLI Pack vs. Skill

Keep base `ahi` focused on the small set of 14 core workspace/runtime primitives
that need in-process path confinement, `PROTECTED` enforcement, parallel read
batching, replay folding, or durable effect ledgers (`read_file`, `list_dir`,
`find_files`, `search_files`, `edit_file`, `edit_files`, `edit_lines`,
`write_file`, `workspace_checkpoint`, `git_inspect`, `plan_scratch`,
`run_command`, `delegate`, `load_skill`).

Classify every other workflow using this three-way boundary:

| Pattern | When to Choose | Canonical Example |
|---|---|---|
| **Out-of-repo standalone CLI package (`ahi-sh/tools` or a private repo)** | The domain requires non-trivial parsing, math, static analysis, or team-specific workflows and should remain loadable on demand without compiling into base `ahi` or depending on any `ahi` crate. | `ahi-sh/tools`: `ahi-pdf`, `ahi-signal`, `ahi-hdl`, `ahi-ip` |
| **Agent-friendly CLI (existing or self-made) + `cli_packs` / `cli_tools` policy** | The workflow wraps external binaries (`cargo`, `ast-grep`, `rust-analyzer`, `ty`, `verilator`, `pytest`, custom ops scripts) or needs deterministic validation, previews, and structured output without bloating `SKILL.md`. | `examples/clis/*.yaml`, `examples/modes/cli-inspect.yaml`, `examples/modes/cli-tools.yaml` |
| **Thin skill (`SKILL.md`, no crate)** | The workflow needs judgment, routing, repository-specific tradeoffs, or human-authorization reminders that a CLI cannot own. Point to a self-describing CLI instead of duplicating its manual. | `.agents/skills/*` |

### Agent-Friendly CLI Checklist

When packaging a workflow as a CLI invoked through `run_command` (or preloaded via `profiles.json` `command`):

- **Offline, side-effect-free `--help` and `--version`:** Short top-level `--help` listing subcommands; per-subcommand `--help` owning flags and concrete examples. `cli_tools` introspection probes (`--help`, `-h`, `--version`, `-V`, and `<ask-subcommand> --help`/`-h`) are enforced with `exact_argv: true` so trailing arguments cannot piggyback on help flags (for example, `mysql -h prod ...` is rejected fail-closed).
- **No TTY assumptions and direct `argv`:** Accept explicit flags and file paths for bulk inputs (`run_command` passes `argv` directly with no shell and `Stdio::null()`). Never hang on interactive prompts when stdin is closed.
- **Truthful `--dry-run` previews:** Mutating subcommands expose a `--dry-run` preview and explicit targets so `ahi.modes.yaml` can `read_only`-approve read/preview subcommands and `ask`-gate mutations.
- **Bounded, clean output:** Emit results on `stdout` and diagnostics on `stderr`, omit banners/spinners when piped, and provide `--json` when structured parsing helps (staying naturally within `run_command`'s 32 KiB/stream cap).
- **Fail-fast actionable errors:** Exit non-zero on missing flags or invalid inputs with a concise corrective invocation on `stderr` rather than relying on defensive checklists in skill prose.

---

## 2. Automatically Enforced Invariants

You do not need to memorize most guardrails — the compiler and `tests/architecture.rs` enforce them:

1. **Exhaustive `BuiltinTool` dispatch:** `src/tools/mod.rs` matches exhaustively on `ahi_policy::BuiltinTool` in `schemas()`, `prepare_with_targets()`, and `grant_prefix()`. Adding a new `BuiltinTool` variant fails compilation until every dispatch site handles it explicitly.
2. **Loadable CLI packs (`cli_packs:`):** Operator manifests live under `<config>/clis/<name>.yaml` (`operator/<name>`) and repo manifests under `<workspace>/.ahi/clis/<name>.yaml` (`repo/<name>`, no symlinks, ≤ 32 KiB, `yaml_safe`). Discovery never grants permission; modes opt in by scoped ID and may only narrow (`read_only_only`, `working_dirs`, `extra_deny`). Workspace-relative executables may pin `command_sha256` (verified before spawn).
3. **Crate-level safety & isolation (`tests/architecture.rs`):** Every pure domain crate under `crates/` must:
   - Be listed in root `Cargo.toml` `[workspace].members`.
   - Pin `rust-version = "1.88"`, `license = "MIT"`, and `[lints] workspace = true`.
   - Use exact `=x.y.z` pins for all dependencies and dev-dependencies.
   - Declare `#![forbid(unsafe_code)]` and `#![cfg_attr(not(test), deny(clippy::unwrap_used))]` in `src/lib.rs`.
   - Never depend on UI, HTTP, Git, CLI, or OS-unsafe crates (`ureq`, `git2`, `ratatui-core`, `crossterm`, `clap`, `rustix`, `rustls`, `ahi-unix`, `ahi-win32`).
4. **Automatic workspace publish ordering:** `scripts/publish-workspace.sh` and `scripts/check-published-members.sh` derive topological publish order directly from `cargo metadata` via `scripts/workspace_members.py`. Never hardcode crate arrays in shell scripts.
5. **Bounded IO & output caps:** Standalone CLI binaries cap local artifact reads and emit compact JSON/text (or `envelope_v1` JSON when `AHI_TOOL_PROTOCOL=1`) naturally within `run_command`'s 32 KiB/stream cap.

---

## 3. Step-by-Step Recipe for a New Loadable CLI Package

Author new standalone CLIs in `ahi-sh/tools` or any private repository following [CLI_TOOL_INTERFACE.md](CLI_TOOL_INTERFACE.md):

1. **Create `tools/<name>/`** in your tool repository (Rust, Python, Go, Zig, or shell — zero dependency on `ahi` crates).
2. **Implement the `ahi-tool` Interface v1 contract:**
   - Offline `--help`, `<subcmd> --help`, `--version`, direct `argv`, no-TTY assumptions.
   - Offline `--ahi-manifest` emitting a valid `version: 2` YAML manifest (≤ 32 KiB).
   - Optional `AHI_TOOL_PROTOCOL=1` `envelope_v1` JSON output separating model `content` from human `summary`/`details`.
3. **Snapshot and verify conformance:** Run `ahi tools pack inspect <bin>` (and `scripts/verify-interface.py` in `ahi-sh/tools`) inside `ahi dev`.
4. **Install and enable explicitly:** Run `ahi tools pack install <bin> --write` (or `--pin --write` for workspace-relative binaries) and opt into `operator/<name>` in `ahi.modes.yaml` under `cli_packs:`.
5. **Verify `ahi` before pushing changes to `ahi-sh/ahi`:**
   ```sh
   just fmt-check
   just lint
   just check-features
   just check-arch
   just doc-check
   just check-links
   just eval-cli-tools
   cargo test --workspace --all-features --locked
   ```
