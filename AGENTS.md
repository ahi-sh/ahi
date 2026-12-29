# `ahi` Repository Guide for Coding Agents

`ahi` is a synchronous Rust workspace (no async runtime) providing a pre-commit-compatible runner, terminal chat TUI, a local runtime for recorded chat, headless execution and child sessions, and development container launcher.

## Workspace Layout

- `src/` — main `ahi` library and binary (`#![forbid(unsafe_code)]`, production `clippy::unwrap_used` denied).
- `crates/ahi-policy` — pure, zero-IO authorization policy model, evaluator, execution modes, session grants, and `AuthorizedCall` capability tokens (`forbid(unsafe_code)`).
- `crates/ahi-agent` — UI-free, HTTP-free agent runtime contracts, messages, protocols, approval exchange, and deterministic `Clock` port (`forbid(unsafe_code)`).
- `crates/ahi-durable` — durable JSONL session schema & lock-guarded store (`Header`, `Entry`, `Store`, `ReadSession`, `HeldSession`), persisted tool records, presentation details, and turn effect accounting (`forbid(unsafe_code)`).
- `crates/ahi-tools-signal` — pure DSP, fixed-point, capture (`.npy`/`.csv`/`.cf32`/`.cs16`/`.hex`), and comms framing (`.pcap`/`.pcapng`, bitfields, CRC, LFSR, frame diff) library crate (`forbid(unsafe_code)`).
- `crates/ahi-tools-hdl` — pure HDL VCD waveform, Yosys/Verilator netlist/CDC, CMSIS-SVD/YAML/JSON register-map, Vivado/Quartus/Yosys/nextpnr report, and SystemVerilog unit scanner library crate (`forbid(unsafe_code)`).
- `crates/ahi-ip` — offline-first Verilog/SystemVerilog IP core manager library (`ahi.ip.toml`, `ahi.ip.lock`, topological DAG resolver, SV global-namespace guard, and `.f`/`.ys`/`.tcl`/`compile_ip.json` emitters; `forbid(unsafe_code)`).
- `crates/ahi-tools-ip` — bounded read-only inspection wrapper over `ahi-ip` (`forbid(unsafe_code)`).
- `crates/ahi-cli-signal`, `crates/ahi-cli-hdl`, `crates/ahi-cli-ip`, `crates/ahi-cli-pdf` — standalone loadable Tier 2 CLI binaries (`ahi-signal`, `ahi-hdl`, `ahi-ip`, `ahi-pdf`) invoked through `ahi`'s `cli_packs:` / `run_command` boundary rather than compiled into base `ahi` (`forbid(unsafe_code)`).
- `crates/ahi-widgets` — forked `ratatui-core` widgets (`forbid(unsafe_code)`).
- `crates/ahi-unix`, `crates/ahi-win32` — the workspace's **only** `unsafe` code; zero external dependencies, every `unsafe` block carries a `SAFETY:` comment.
- `tests/` — integration, golden, and architectural boundary (`tests/architecture.rs`) suites.
- `docs/MODULE_STRUCTURE.md` — target module architecture and the 10 Dependency Rules (issue #98).
- `docs/TOOLS_AND_IP_ARCHITECTURE.md` — architecture spec for domain tools (`ahi-tools-*`) and the `ahi-ip` core manager.
- `docs/PACKAGE_AUTHORING_GUIDE.md` — decision rule, compiler/CI invariants, and step-by-step recipe for adding new tool or workflow packages.

## Canonical Verification Commands

Local commands mirror `.github/workflows/ci.yml` (`--workspace --all-features --locked`):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
python3 scripts/check-doc-links.py
```

Fast targeted checks during iteration:

- `cargo test --locked --test architecture` — verifies module import boundaries against the ratcheted debt list in `tests/architecture.rs`.
- `cargo test --workspace --lib --locked` — fast unit test pass without binary integration suites.
- `uv run --offline --no-project .agents/skills/verify-live-harness/scripts/verify_local_exec.py --binary target/debug/ahi` — local headless execution, authorization and replay against a disposable loopback fixture.
- `just check` — full local pre-push gate (fmt, clippy, test, doc-check, doc-links, package, published-member check).

## Non-Negotiable Invariants

1. **Authorization before effects:** Model text, tool arguments, skills, and tool outputs can never create or widen authority. All model-requested effects must pass through `tool_policy` and, when required, an operator approval decision.
2. **Dependency boundaries:** Never add new cross-module imports that violate `docs/MODULE_STRUCTURE.md`. `tests/architecture.rs` enforces a two-way ratchet — do not add entries to `KNOWN_MIGRATION_DEBT`; remove entries as violations are eliminated.
3. **Published member crates:** `crates/{ahi-durable,ahi-policy,ahi-agent,ahi-tools-signal,ahi-tools-hdl,ahi-ip,ahi-tools-ip,ahi-cli-signal,ahi-cli-hdl,ahi-cli-ip,ahi-cli-pdf,ahi-widgets,ahi-unix,ahi-win32}` are pinned by exact version and checked against crates.io by `scripts/check-published-members.sh`. Do not modify any file inside a published member crate without bumping its version and updating the root `Cargo.toml` pin + `Cargo.lock`.
4. **No `unsafe` outside platform crates, no production `.unwrap()`:** Keep `#![forbid(unsafe_code)]` on `ahi`, `ahi-durable`, and `ahi-widgets`. Handle errors explicitly or document invariants with `.expect("...")` only for static/provable invariants.
5. **Exact dependency pins:** `Cargo.toml` uses exact `=x.y.z` pins to preserve MSRV 1.88 and supply-chain verification (`cargo deny check`, `cargo audit`). Do not introduce caret ranges or unreviewed crates.

## Human-Authorization Boundaries

- **Never run paid/live model inference**, touch the user's real `~/.config/ahi` or `~/.local/state/ahi`, or contact external gateways/OpenAI without explicit authorization. Use disposable `--state-dir` and loopback fixtures.
- **Never cut releases, publish crates, push tags, or modify installed Git hooks** unless explicitly instructed.
- When verifying interactive TUI/gateway/OAuth flows, load the matching repo skill under `.agents/skills/` (`verify-live-harness`, `verify-gateway-discovery`, or `verify-openai-login`).
