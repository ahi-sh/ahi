---
name: verify-live-harness
description: Exercise ahi interactively after changes to tool schemas, permissions, skill loading, AGENTS.md loading, capability summaries, mode selection, streaming, chat queue controls, or session exit. Verify model-chosen arguments, actual effects, and what the operator saw. Live inference requires separate authorization.
references:
  - command-cwd.md
---

# Verify a harness change with a real model

Pick the smallest probe that would distinguish the new behavior from the old. Do not run the whole matrix by default. Use a disposable workspace, the checkout's freshly built binary, and an explicitly authorized model, turn count, and surface. Never send real project files, credentials, or user conversations as test data. For a picker-only change, exercise the picker without submitting a model turn.

## Queue controls without live inference

For queue interaction, layout, or dispatch changes, build the checkout binary and run the maintained terminal workflow from the repository root:

```sh
cargo build --locked --bin ahi
uv run scripts/smoke-model-picker.py --binary target/debug/ahi --queue-manager-only --capture-directory target/chat-queue-captures
```

This probe uses disposable state and a loopback HTTP fixture in local chat. It needs POSIX pseudo-terminals and local listeners. It does not need personal credentials or an external model service. Inspect the request-order assertions and the 80×24 and 40×12 captures. The controls and dispatch contract are documented in `docs/CHAT_QUEUE.md`.

If local listener creation fails with `Operation not permitted`, rerun with the required local execution permission. Preserve failure output and captures when an assertion fails. Correct the implementation or fixture, then repeat only this focused probe. The probe removes its disposable state. Do not broaden this check into paid inference.

## Model instruction context without live inference

For AGENTS.md loading, instruction precedence, capability summaries, or provider instruction encoding, build the checkout binary and run:

```sh
cargo build --locked --bin ahi
uv run --no-project --offline scripts/smoke-model-picker.py --binary target/debug/ahi --model-instructions-only --capture-directory target/model-instruction-captures
```

The POSIX fixture supplies disposable home, repository, policy, and state directories. Its loopback HTTP service captures all three provider encodings. It verifies local chat, next-turn refresh, fixed continuation snapshots, actual permitted effects, runtime denials, protected instruction files, invalid instruction files, and exclusion of instructions from durable history. Do not substitute a real home or credentials for this probe. No external model authorization is needed for the local fixture. See `docs/MODEL_CONTEXT.md` for the source and precedence contract.

Check the reported Git layout results. The fixture exercises nested linked worktrees and separate metadata. SHA-256 and reftable cases require local Git support for initializing those formats.

For request-size, tool-output, or skill-visibility changes, also run `cargo test --all-features --lib agent::backend::http::tests`. The loopback tests inspect the system text and tool schemas and exercise explicit and automatic skill loads. Check that the provider receives the final batch when the complete request fits, even after more than 256 KiB of tool results in one turn. For an oversized continuation, check that the results are recorded and the provider receives no further request. In the terminal fixture, the compact prefix must disclose omitted policy rules and remain identical on continuation. Run the terminal script without a focus flag to check exact UTF-8 byte limits through the UI.

For skill discovery, start in a subdirectory of the fixture worktree. Check the first request for the scoped skill ID and permitted relative script paths. Use a marker in the command working directory to verify that the first tool call ran there. The focused HTTP fixture exercises the script independently of a skill load.

Local listeners and pseudo-terminals must be permitted. Keep failure captures for diagnosis. The probe removes its disposable state. After a failure, correct the implementation or fixture and rerun this focused workflow before considering live inference.

## Compare read strategies without live inference

Use this check when a model repeatedly reads files or when changing retrieval guidance, tool schemas or batching. Run from the repository root on POSIX with Python 3.10 or later and local HTTP listeners available.

```sh
cargo build --locked --bin ahi
uv run --offline --no-project .agents/skills/verify-live-harness/scripts/verify_read_strategy.py \
  --binary target/debug/ahi
```

The script creates disposable files, policies and sessions. It checks the same four codes for each plan, the exclusion and denial of `read_files` under a legacy grant, and denial of a private path. Expect five provider requests for serial reads and two for grouped calls or a search with context. On a 600-line file, only the second of three consecutive pages should suggest search, and only when search is available. Compare body sizes only within a policy group. Paths can change the byte counts.

Append `--compare-modes` to compare the [retrieval modes](../../../docs/RETRIEVAL_MODES.md) with fixed reads and increasing numbers of unrelated search matches. Check that the INI glob excludes the unrelated matches. The long-line control must miss all four codes. Local extraction must recover all four and deny a search above the allowed directory.

Append `--compare-commands` to run installed `rg`, `fd` and `sed` through scoped command rules in the fixture. If any executable is missing, run the native comparison alone. If the tool lists differ, check the selected binary and the effective schemas before changing guidance. A loopback bind error requires a host that permits local listeners.

Scripted replies fix the tool choices. Use [recorded tool groups](../../../docs/MODEL_CONTEXT.md#inspect-a-recorded-turn) from an authorized session to diagnose actual model choices. Obtain explicit permission before running live inference.

The repeated evidence plan searches, rereads the same lines, widens the read and repeats the search. Expect new advisories after rounds two and four. Earlier messages and schemas must stay stable. The smaller request budget must omit the last advisory. The tightest budget must also omit the earlier advisory without losing a call or adding a network attempt. If either check fails, compare the final tool message with the recorded result. Only the outgoing message can contain the advisory. See [repeated retrieval](../../../docs/MODEL_CONTEXT.md#repeated-retrieval-in-one-turn).

## Verify the context manager offline

Run `cargo test --locked --lib prepared_view` and the [repeated-search benchmark](../../../docs/RETRIEVAL_MODES.md#measure-repeated-searches). Omit `--baseline` to check the current binary alone. Check both 16 and 32 rounds. Report total bytes and final request bytes separately. Check prefix changes and original recorded results. Use reported cached input with its measurement coverage for cache claims.

## Compare live retrieval decisions

For a runtime comparison, count advisories on the last tool message at the disposable relay. Retain counts only. Count exact repeats separately by comparing successful calls with earlier rounds in the same turn. A different tool can return the same lines. A repeated call can also occur alongside new evidence. Report later rounds after evidence separately from both counts. If no advisory reached a model, the comparison cannot establish its effect.

1. Confirm the authorized model ID in the current gateway catalog. Keep the operator's saved selection unchanged. Run the offline comparison above before spending turns.
2. Build the two revisions with matching features. Save the absolute binary paths. Use a fresh state directory and a read-only policy outside the fixture workspace for each turn. Allow `read_file`, `search_files` and the legacy `read_files` name on both revisions to test schema filtering.
3. For the known-file pair, use the prompt in `scripts/verify_read_strategy.py`. Give four INI files fresh hidden codes after `[station]`. Reuse the files between builds.
4. For the discovery pair, add `list_dir` and `find_files` to both policies. Put a 600-line `production.ini` and a decoy `example.ini` in each of four region directories under `records/`. Place the codes on lines 365, 418, 471 and 524 after the station headings. Fill other lines with comments. Ask “What are the station codes configured in production under records/? Report the code for each region in region number order.” Reverse build order for this pair.
5. Check each answer against the hidden codes and the successful tool results. Report tool groups, individual call errors, provider attempts, elapsed time and any changes to files. Distinguish repeated pages from targeted reads that depend on search matches. Keep actual model choices separate from scripted controls. A single pair cannot establish a change in loop frequency.

For a context comparison, keep the tool's zero-line default fixed. Record the requested context radius for every search and the first round whose successful results contain all four codes. Count later file reads separately from later searches. A model can skip a file read and still request another round. Compare aggregate request bytes as well as round counts. A large read can increase traffic even when the model finishes in fewer rounds.

For multiple models, use the same synthetic files across models. Each additional model requires its own authorized four turns. Check the served model list and record whether catalog metadata was available. Keep gateway addresses, credentials, session IDs, raw transcripts and file contents out of shared results.

For coding-project exercises, derive the question from the workflow and use invented code, fixtures and identifiers. Keep the answer key outside the model workspace. Verify it by running the synthetic programs independently. Then exercise the read-only harness with a scripted provider. A passing scripted run demonstrates that the tool results contain the required fields. It does not evaluate the model's interpretation. Budget two live turns per project question per model for a paired comparison. Record rounds after the first complete evidence separately from rounds needed to obtain missing fields.

## Compare thinking levels

After changing the selector, run the [gateway discovery terminal check](../verify-gateway-discovery/SKILL.md). Inspect the `metadata-thinking-choices` capture. Confirm the default label, distinct menu choices, alias resolution after restart and refusal of unsupported selections without a saved change. For cross-client comparisons, first record clean startup requests without field overrides. Then match explicit efforts and verify the transmitted value on every request. Keep these results separate.

1. Use one binary, one synthetic fixture and fresh state per turn. With a scripted Chat Completions relay, run `ahi exec --thinking` for each selected level. Compare the actual `reasoning_effort` on every outgoing request with the [metadata rules](../../../docs/MODEL_CONTEXT.md#thinking-levels-and-gateway-defaults). Default must omit the field. Profiled off must send `none` when advertised. Legacy off omits it. Confirm the canonical wire value for each alias.
2. For a catalog check, obtain permission for metadata reads. Preserve both the advertised model flags and provider defaults. Treat an unlisted model as unknown. Record only the flags and the observed field values. Keep responses scripted.
3. Stop before inference if selected levels resolve to the same effective effort, including the advertised default. Exercise overrides only in disposable metadata. Obtain explicit permission for any live override, model IDs and exact turn count. Multiply models, tasks, levels and repetitions. Keep the build fixed and rotate the level order.
4. Compare variation in grouped tool names within each level before comparing levels. Check exact repeats, rounds after coverage and strict answer scores separately. On rejection, keep sanitized partial results and stop. Do not infer server behavior from an HTTP success alone.

## Local chat and child sessions

Use disposable POSIX terminals, loopback listeners and the checkout binary after changes to admission, cancellation, history or delegation. Run from the repository root.

```sh
cargo build --locked --bin ahi
uv run --offline --no-project scripts/smoke-model-picker.py --binary target/debug/ahi --local-runtime-only
uv run --offline --no-project .agents/skills/verify-live-harness/scripts/verify_local_children.py --binary target/debug/ahi
```

Check the TUI and exec result records, writer exclusion, no-history behavior, policy changes and command cancellation. The old socket location must remain untouched with no socket, a stale socket and a listening socket. Check that child work requires an active authorized parent. A killed child can have effects. Inspect both disposable histories before investigating a mismatch. Never retry an uncertain edit against operator data. See the [local runtime design](../../../docs/STORAGE_FIRST_RUNTIME.md#4-move-chat-and-local-children-onto-that-path).

## Session recording failures

Use this check after changing session admission, recording, tool execution or provider continuation. It requires a POSIX host with a loopback listener and file size limits. Run from the repository root.

```sh
cargo build --locked --bin ahi
uv run --offline --no-project .agents/skills/verify-live-harness/scripts/verify_recording.py --binary target/debug/ahi
uv run --offline --no-project .agents/skills/verify-live-harness/scripts/verify_recovery.py --binary target/debug/ahi
uv run --offline --no-project .agents/skills/verify-live-harness/scripts/verify_local_exec.py --binary target/debug/ahi
```

The first script runs local exec against a disposable provider. It creates a separate home, state, policy and workspace for each case. It allows only two proposed edits to one fixture file. Check all four outcomes.

- Control completes both edits, records both results, sends two requests and exits 0.
- A file limit derived from the control cuts the first provider attempt. No request or edit occurs.
- A length conflict before dispatch leaves the file unchanged and reports `effects=none`.
- A 4096-byte file limit interrupts result recording after the first edit. The file contains only that edit and the result reports `effects=unknown`.

All three failures must exit 7. Only the last two reach the provider, once each. A blocked listener or failed control is inconclusive. If the record size changes, verify that the limits still cut the expected entries. Never inject a fault into a real session or repeat an uncertain edit. Temporary directories are removed on exit. This check covers neither interactive display nor power loss. See the [storage-first runtime audit](../../../docs/STORAGE_FIRST_RUNTIME.md#verification-evidence-and-next-checks).

The second check requires Python 3.10 or newer. It kills only its own disposable exec subprocesses while the provider holds the first or second request. Expect a competing writer refusal, read-only inspection, no repeated inference, exact settled replay, unknown interrupted effects, and preserved outcomes after export and import. The fixture also cuts a terminal transaction, changes an interior record and migrates a legacy file. A failed assertion can indicate a changed format or a recovery regression. Check the reported boundary before changing the fixture. Never repair or replace operator history to run these checks.

The third check requires a Unix socket. Keep the default exec routing. A connection to the disposable `serve.sock` indicates a routing regression. Check for two provider attempts, ordered read results, one edit and two denials. Losing the result file must leave a retry able to recover the exact document without new requests or changes to the session. The check observes records at dispatch. It cannot prove power-loss durability. See [local execution](../../../docs/STORAGE_FIRST_RUNTIME.md#3-give-local-exec-one-complete-turn).

For terminal parity, run `scripts/smoke-model-picker.py` through `uv run --offline --no-project` with `--binary target/debug/ahi`. Run `--stream-recovery-only`, `--session-details-only` and `--post-tool-failure-only` separately. These checks require a POSIX terminal and disposable loopback sockets.

## Search and mode verification

Run `uv run --no-project --offline scripts/smoke-model-picker.py --binary target/debug/ahi --workspace-modes-only` for changes to mode or launch-directory handling. The nested fixture has different files at the same relative path under the Git root and the launch directory. It switches back from Full Access to Trusted and verifies that the next turn refuses absolute paths.

For concurrent read batches, run the HTTP checks above. Run `cargo test --all-features --lib measure_parallel_read_batch -- --ignored --nocapture` to measure the same eight reads sequentially and together. A single-CPU host executes the calls serially.

For structural and semantic search, run the ignored CLI acceptance tests individually with the operator analyzers on the test process's PATH. See [source search](../../../docs/SOURCE_SEARCH.md) for provider requirements. In the ast-grep fixture, check that a malformed pattern reports a syntax error and an empty C search names the parsed node kind. Use `selector: "call_expression"` with `emit($X);` to verify nested calls and their replacement ranges. In the Verilator fixture, check named ports against the selected build and ensure a partial structural pattern preserves the source during preview. Inspect both the tool messages in the loopback request and the unchanged source after a preview. If a provider is unavailable, record which acceptance case could not run.

For an enclosing-node rule, use the Rust fixture in `code_search::`. Compare the same method call inside an impl and in a free function, then check the scoped diff. For HDL, build the pinned SystemVerilog grammar using `ahi tools setup` and set `AHI_SYSTEMVERILOG_GRAMMAR` in the test process. With ast-grep and Verilator on PATH, run `cargo test --locked --all-features --test exec hdl_search:: -- --include-ignored`. Check the reported UTF-16 range after a non-ASCII prefix, a module assignment with an interface decoy, and a literal `$display` call. Compare source bytes after the preview. Run the built-in instance and selected-port lookup fixture under the same configuration.

For Python symbol changes, put an operator-provided `ty` executable and an isolated uv-managed Python on the serving process's `PATH`. Run the model-facing symbol and structural checks separately:

```sh
cargo test --locked --all-features --test exec python_symbols:: -- --ignored
cargo test --locked --all-features --test exec code_search:: -- --ignored
```

The first check needs ty. Trace an imported alias from a call to its original definition and back to its uses. Compare workspace-relative paths and one-based UTF-16 ranges, including a call after a non-ASCII character. Check an unrelated declaration with the same name. The second check needs ast-grep. Compare matched source with a multiline Python call and check that a comment containing the same spelling is excluded. Inspect the returned tool content on failure: a successful CLI exit can still carry a provider error.

## Choose a probe

For numbered reads, line edits, or search context, run `cargo test --all-features --lib tools::` and the HTTP checks above. Inspect the model-facing result separately from the local preview. A write-only line edit should send the affected ranges to the loopback provider and show the original text only in the local diff.

| Change under test | Ask or do in the UI | Independent evidence |
|---|---|---|
| `read_file` | Seed a file with a fresh marker **not in the prompt**; ask what the file says. | Recorded path and tool content contain the expected file name and marker respectively. |
| `list_dir`, `find_files`, `search_files` | Create nested files plus a decoy outside the requested root. Ask for a listing, a filename, or a distinctive line, naming the tool when testing its contract. | Inspect the selected tool, root, and result; check the expected relative paths and absence of the decoy. |
| `write_file`, `edit_file` | Ask for one new fixture file or one replacement in a seeded file. | Compare exact bytes on disk; for an edit, check untouched surrounding lines. A success sentence is not evidence. |
| `run_command` | Ask for one harmless process, no shell. | See [the cwd probe](command-cwd.md) for a runnable fixture and an offline call/result checker. |
| `load_skill` | Create a temporary `repo/probe` skill with a hidden marker. Ask to load it; for manual-only behavior, explicitly select it in the skills picker. | Match scoped ID and returned marker. Seeing a catalog description is not loading the body; reading it is not script execution. |
| `delegate` | Run the local child check above with a disposable recorded parent. Use `local_profile: workspace`. | Check the parent task, child session, follow-up history, cancellation and refusal after a policy change. |
| Mode selection and enforcement | In `/mode`, inspect entries, move the highlight, cancel, then reopen and select. Compare the **same** write request in Read-only and Read-write using separate fixtures. For custom modes, choose a tool/path that the modes treat differently. | Check the displayed selection, draft preservation, actual file state and recorded calls/results. A queued mode must not change a running turn. Don't claim an unimplemented picker or mode works. |
| Ask/deny policy | Use a policy that asks for one harmless write. Decline it; with another authorized turn, accept in a fresh fixture. | Capture the approval interaction and compare disk state. If the model never calls a hidden tool, report “not invoked,” not “runtime denial verified.” Use a deterministic harness test for a forced denied call. |
| Streaming and exit | Observe a wrapping, multiline answer on the terminal under test. Quit normally. | Compare live screen, stdout after restore, and saved assistant message separately. A clean recording cannot establish a clean Rex redraw. |

## Run and report

1. Run `cargo build --locked --bin ahi` from the repo; save the binary's absolute path before changing directory. Seed only the chosen fixtures. For policy tests put a narrowly scoped `--tools` file **outside** the workspace. For workspace policy discovery, put the intended `ahi.modes.yaml` **inside** it instead. Use only schema supported by the binary under test.
2. From the fixture root, start the binary with `tui` (plus `--tools` if applicable). Keep recording enabled. Select the authorized model and intended mode. For Rex changes exercise Rex itself.
3. Submit a natural-language request. Don't supply the JSON template or the expected hidden value. Observe picker state, approval prompt, streaming, and exit only where relevant. On failure, don't broaden permissions or spend another turn without authorization.
4. Inspect `ahi session show "$id" --json` with the same binary/state. Pair each assistant `calls[].id` with its tool `result.call_id`; inspect arguments, exit code and content/presentation. Compare against the fixture and the observed screen. Distinguish a malformed request, a policy decision, an execution error and a display-only failure.
5. Report binary version, model, surface, requested/active mode, fixture, session ID and separate verdicts for invocation, effect and display. Mark unobserved layers **not tested**. Keep captures local, then remove only the disposable fixture.


## Verify per-call SSH and build evidence

Run `cargo test --locked --all-features --test exec build_context:: -- --include-ignored` for build inspection. Installations of Clang, uv, Cargo, Icarus Verilog, Verilator and Yosys must already be available for the toolchain fixture.

Run `cargo test --locked --all-features --test exec ssh_command:: -- --ignored` on a host with an OpenSSH client and server that support a disposable loopback login. The fixture creates temporary keys, a known-hosts file and separate local and SSH checkout directories. Check the target name advertised to the model, exact remote argument values, execution directory, exit status and policy denials. Use the tool result from the build host to establish which compiler and header the selected translation unit used. The operator configuration and policy examples are in `docs/BUILD_CONTEXT.md`.

For source navigation, run `cargo test --locked --all-features --test exec navigation_ -- --include-ignored`. Verify that a returned declaration range opens the intended source lines. Trace two configured executables and two hardware instances sharing a definition. Check a Python dispatch site that depends on runtime input.

For build diagnostics, run `cargo test --locked --all-features --test exec command_diagnostics:: -- --include-ignored` plus the SSH checks above. Set `AHI_TEST_PYTHON` to an existing Python interpreter with pytest if the uv default lacks pytest. Use the actual C/C++, Rust and HDL tools. Compare the recorded source and command with their output. Check a refused SSH connection separately from a remote program exiting 255. Recheck a matching source after editing the local copy, then rerun a corrected build. See `docs/BUILD_CONTEXT.md` for log retention and source mapping.
