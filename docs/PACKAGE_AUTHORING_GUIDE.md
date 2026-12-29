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
| **Pure `crates/ahi-<domain>` library + standalone `crates/ahi-cli-<domain>` binary + CLI pack manifest** | The domain requires non-trivial parsing, math, or static analysis over local artifacts (with zero network/UI/unsafe code) and should remain loadable on demand without bloating base `ahi` or every-turn schemas. | `crates/ahi-tools-signal` + `ahi-signal` (`examples/clis/ahi-signal.yaml`), `crates/ahi-tools-hdl` + `ahi-hdl`, `crates/ahi-ip` + `ahi-ip`, `ahi-pdf` |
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
5. **Bounded IO & output caps:** Standalone CLI binaries under `crates/ahi-cli-*` cap local artifact reads (32 MiB, or 64 MiB for PDFs) and emit compact JSON/text naturally within `run_command`'s 32 KiB/stream cap.

---

## 3. Step-by-Step Recipe for a New Loadable CLI Package

1. **Create the pure library crate (if non-trivial parsing/math):** Add `crates/ahi-tools-<domain>/{Cargo.toml,README.md,src/lib.rs}` reusing only existing workspace-pinned dependencies wherever possible.
2. **Create the standalone CLI binary:** Add `crates/ahi-cli-<domain>/{Cargo.toml,README.md,src/lib.rs,src/main.rs}` with `#![forbid(unsafe_code)]`, `rust-version = "1.88"`, `license = "MIT"`, `[lints] workspace = true`, exact `=x.y.z` pins, and the Agent-Friendly CLI Checklist (`--help`, `<subcmd> --help`, `--version`, `--json`, bounded stdout, fail-fast stderr).
3. **Add a shipped CLI pack manifest (or `--ahi-manifest`):** Add
   `examples/clis/ahi-<domain>.yaml` (or implement `--ahi-manifest` and optional
   `AHI_TOOL_PROTOCOL=1` `envelope_v1` per [CLI_TOOL_INTERFACE.md](CLI_TOOL_INTERFACE.md)
   so external tool repositories can be installed via `ahi tools pack install <bin> --write`
   and optionally projected with `expose: tools`).
4. **Add golden fixtures, fuzz coverage, and offline tests:**
   - Add unit tests in `crates/ahi-cli-<domain>/src/lib.rs`, golden fixtures in `tests/domain_golden.rs`, and parser fuzz coverage in `tests/fuzz_corpus.rs`.
5. **Verify before pushing:**
   ```sh
   just fmt-check
   just lint
   just check-features
   just check-arch
   just doc-check
   just check-links
   just eval-cli-tools
   cargo test --workspace --all-features --locked
   cargo +1.88.0 check --workspace --all-features --locked
   ```
