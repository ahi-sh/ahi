# Domain Tool & Workflow Package Authoring Guide

This guide defines **when** to add a new workspace crate or tool to `ahi`, the **invariants enforced automatically** by the compiler and CI, and the **step-by-step recipe** for adding a new domain package cleanly.

---

## 1. Decision Rule: Crate vs. Engine+Wrapper Pair vs. Agent-Friendly CLI vs. Skill

Before creating a crate or writing a long skill file, classify the workflow using this four-way boundary:

| Pattern | When to Choose | Canonical Example |
|---|---|---|
| **Pure `crates/ahi-tools-<domain>` crate** | The domain requires non-trivial parsing, math, or static analysis over workspace artifacts with zero/minimal shared dependencies and zero network/UI/process IO. | `crates/ahi-tools-signal` (`inspect_signal`), `crates/ahi-tools-hdl` (`inspect_hardware`) |
| **`crates/ahi-<engine>` + `crates/ahi-tools-<engine>` pair** | Humans also need a first-class mutating CLI/CI workflow (`init`, `lock`, `emit -o`) while agents need a strictly read-only, 64 KiB-bounded inspection layer over the same graph/engine. | `crates/ahi-ip` (`ahi ip`) + `crates/ahi-tools-ip` (`inspect_hardware` IP ops) |
| **Agent-friendly CLI + `cli_tools` policy (no Rust crate)** | The workflow is procedural, wraps external binaries (`cargo`, `verilator`, `pytest`, custom ops scripts), or needs deterministic input validation, previews, and structured output without bloating `SKILL.md`. | `examples/modes/cli-tools.yaml`, `run_command` with `ahi.modes.yaml` `cli_tools` |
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
2. **Policy independence:** `BuiltinTool` in `crates/ahi-policy` is **never** `#[cfg(feature = ...)]`-gated. When an optional Cargo feature is compiled out, `schemas()` omits the tool and `prepare_with_targets()` fails closed with an explicit `"not enabled in this build"` error (verified by `every_builtin_tool_has_explicit_schema_or_feature_fail_closed` in both `--all-features` and `--no-default-features`).
3. **Crate-level safety & isolation (`tests/architecture.rs`):** Every pure domain crate under `crates/` must:
   - Be listed in root `Cargo.toml` `[workspace].members`.
   - Pin `rust-version = "1.88"`, `license = "MIT"`, and `[lints] workspace = true`.
   - Use exact `=x.y.z` pins for all dependencies and dev-dependencies.
   - Declare `#![forbid(unsafe_code)]` and `#![cfg_attr(not(test), deny(clippy::unwrap_used))]` in `src/lib.rs`.
   - Never depend on UI, HTTP, Git, CLI, or OS-unsafe crates (`ureq`, `git2`, `ratatui-core`, `crossterm`, `clap`, `rustix`, `rustls`, `ahi-unix`, `ahi-win32`).
4. **Automatic workspace publish ordering:** `scripts/publish-workspace.sh` and `scripts/check-published-members.sh` derive topological publish order directly from `cargo metadata` via `scripts/workspace_members.py`. Never hardcode crate arrays in shell scripts.
5. **Bounded IO & output caps:** Thin adapters under `src/tools/` must use `src/tools/domain_adapter.rs` (`read_bounded_bytes`, `read_bounded_text`, `serialize_bounded_json`) so the 32 MiB artifact cap and 64 KiB model-output cap are enforced identically across all domain tools.

---

## 3. Step-by-Step Recipe for a New `ahi-tools-<domain>` Crate

1. **Create the pure crate:** Add `crates/ahi-tools-<domain>/{Cargo.toml,README.md,src/lib.rs}` reusing only existing workspace-pinned dependencies wherever possible.
2. **Wire workspace & feature flag:** Add `"crates/ahi-tools-<domain>"` to `[workspace].members`, add an optional dependency in root `Cargo.toml`, and define `tools-<domain> = ["dep:ahi-tools-<domain>"]` under `[features]`.
3. **Register policy contract (if introducing a new top-level tool name):** Add the `BuiltinTool` variant in `crates/ahi-policy` (bump `ahi-policy` and `ahi-agent` versions if already published on crates.io — see `scripts/check-published-members.sh`). Prefer extending an existing domain facade (`inspect_signal` or `inspect_hardware`) when operations naturally belong there.
4. **Add the thin adapter:** Create `src/tools/<domain>.rs` (`#[cfg(feature = "tools-<domain>")]`) using `super::domain_adapter` helpers and lexical `normalize_relative_path` checks in `prepare()`. Wire its arms into `src/tools/mod.rs`.
5. **Add golden fixtures, fuzz coverage, and offline workflow evals:**
   - Add representative real-world-shaped fixtures under `tests/fixtures/domain/` and assertions in `tests/domain_golden.rs`.
   - Add every new parser entry point to `tests/fuzz_corpus.rs` (gated by `#[cfg(feature = "tools-<domain>")]`) to prove panic-freedom on malformed/truncated inputs.
   - Add an offline multi-step scenario to `scripts/eval-domain-tools.py`.
6. **Verify before pushing:**
   ```sh
   just fmt-check
   just lint
   just check-features
   just check-arch
   just doc-check
   just check-links
   just eval-domain
   cargo test --workspace --all-features --locked
   cargo +1.88.0 check --workspace --all-features --locked
   ```
