# Adopting the Pi Durable architectural pattern in ahi

Exploration branch `explore/pi-durable-pattern`. This documents the decision
against https://earendil.com/posts/pi-durable/ (2026-10-01) and the first
prototype slice. It is a proposal for review, not an approved migration.

## Decision: port the pattern, do not embed the package

Option 1 was to build on `@earendil-works/pi-durable` directly. That is
rejected for ahi:

- Pi Durable is TypeScript on a JavaScript runtime. ahi is synchronous Rust
  with `#![forbid(unsafe_code)]`, exact-pinned dependencies, and
  `cargo deny`/`cargo audit` supply-chain verification. Embedding a JS runtime
  or shelling out to a Node service breaks every one of those invariants.
- Two runtimes means two storages, two authorization boundaries, and a wire
  between them — the opposite of storage-as-truth.

Option 2 is adopted: a much closer match of their battle-proven architectural
pattern, implemented in Rust inside ahi's existing workspace structure.

## The three switches

Pi Durable differs from ahi's current architecture in three decisions. Each is
a direction, not a feature.

1. **Hosting model: storage is the truth; the process is disposable.**
   Today `ahi serve` is the architecture: the daemon owns sessions and the TUI
   attaches to it. Target: an embeddable harness opens over `ahi-durable`
   storage directly (`Runtime::open`). The daemon becomes one embedder among
   several (TUI in-process, daemon for remote/attach), not a prerequisite.
   "One process owns a storage at a time, and other clients attach to that
   process" — `Store::hold` already implements exactly this rule.

2. **The embedder defines the wire.**
   Today `src/service/wire.rs` is a fixed, versioned protocol. Target: the
   harness commits and exposes committed state; transports are adapters. The
   op-stream (`watch`: every committed entry, small enough for a socket) is the
   primitive; the existing service wire becomes one adapter over it, and a
   future coding-agent-shaped event stream is another.

3. **Client scope: multiplayer, not one operator.**
   Any client can attach late, read the committed view, subscribe to deltas,
   and steer (queue/submit). Joining late always reads from storage, never
   from a replayed event log.

## What the prototype slice proves (`src/runtime/`)

The prototype is a working harness over the *existing* published
`ahi-durable` schema, with unit tests proving each Pi Durable property:

- **Root is stable across restarts.** `Runtime::open` creates the root
  conversation on first use and finds the same one after every restart
  (earliest lineage-less session by `started`/`id`).
- **Submissions are exactly-once.** `submit(prompt, request_id)` keys the turn
  by `run_id`; a retried settled submission returns the recorded answer and
  records nothing; a retried interrupted submission adopts the stored prompt
  entry instead of duplicating it.
- **Crashes classify themselves.** `resume()` reads entries after the last
  closed `turn` and reports `InterruptedSubmission`, `InterruptedToolCall`
  (spawned without a result), and `PartialAnswer` (stream checkpoints are
  recovery data, never replay).
- **Views are committed state.** `view()` projects the transcript from entries
  alone; `subscribe()` hands out future committed deltas, and a slow or
  detached client is dropped and re-snapshots — join-late is always from
  storage.

## Where the published schema must grow

The prototype deliberately worked around two limits of the `ahi-durable`
schema. The real migration edits `crates/ahi-durable`, which is a published
member crate pinned by exact version — each change requires a version bump, a
root `Cargo.toml` pin update, and a `Cargo.lock` refresh.

1. **Submission intent is not stored before it runs.** ~~Exactly-once across
   a crash keys on `find_turn(run_id)` (settled only) and prompt-text
   adoption (interrupted).~~ **Resolved in slice 2:** `Kind::Submission` now
   records intent atomically before the turn starts, and adoption reads the
   stored intent instead of matching prompt text.
2. **No replay-safety declaration on tools.** Pi Durable's `replay: "safe"`
   tells recovery whether to rerun a cut-off tool call. ahi's
   `CommandStarted`/tool-result pair already records that a command spawned;
   the missing piece is a per-tool safety flag consulted by recovery, which
   belongs next to the tool definitions in `src/tools` and the policy layer
   (`ahi-policy`), since rerunning is an authorization question too.
   **Open — targeted by slice 3.**

## Migration slices

Each slice ends in a verifiable state and ships separately.

1. **This branch:** `src/runtime/` prototype (no published-crate changes, no
   daemon, no model calls). Done here.
2. **Schema slice:** submission entries + replay-safety metadata in
   `ahi-durable` (version bump), `Runtime` switched onto them; golden tests
   for the new entry kinds.
3. **Turn slice:** move `src/agent/backend/tool_loop`'s step boundaries onto
   the harness's task model — every model request, tool call, and compaction
   records a checkpoint before it proceeds. Approval decisions stay in
   `ahi-policy`/operator flow; authorization before effects is unchanged.
4. **Front-end slice:** the TUI's default path opens the harness in-process
   (standalone becomes the default); `ahi serve` becomes an optional embedder
   for remote attach (`--via`) and multi-client scenarios. The daemon no
   longer owns truth; it holds the lock while clients attach.
5. **Multiplayer slice:** op-stream subscription over the service wire, plus
   steering (submit-while-busy) semantics on the wire adapter.
6. **Later, evidence-gated:** fork-at-entry (`path_to_root` already gives
   copy-free parent history for sub-agent lineage), background compaction,
   handoff/reset, and typed documents committed atomically with entries.

## Implementation log

Each slice records what changed and the verification evidence, as it lands.

### Slice 1 — `src/runtime/` prototype (commit `1d59e44`)

Scope: embeddable harness over the existing `ahi-durable` schema; no daemon,
no model calls, no published-crate changes.

Outputs:

- `src/runtime/harness.rs` — `Runtime` (open/submit/settle/resume/view/
  subscribe), `Submission`, `UnfinishedTurn` classification.
- `src/runtime/view.rs` — committed-state transcript projection
  (`ConversationView`, `TranscriptItem`; checkpoints never project).
- `src/lib.rs` — `pub mod runtime;` registration.

Verification at close: clippy `-D warnings` clean; fmt clean; architecture
boundary tests pass; doc-links clean; 598 lib tests pass, including 6 new
runtime property tests (stable root across restart, exactly-once settled
submissions, interrupted-submission adoption, tool-interruption
classification, checkpoints-never-replay, committed-delta subscription).

Known limits carried into slice 2: interrupted-submission adoption keyed on
prompt text; no replay-safety declaration on tools.

### Slice 2 — submission-intent entries in `ahi-durable`

Scope: exactly-once keyed on stored intent, not prompt text.

Schema change (`crates/ahi-durable/src/session.rs`):

- New `Kind::Submission { run_id, prompt_sha256 }`: a submission's durable
  intent, recorded in the same atomic append as its operator prompt and
  before any work runs; a `turn` entry carrying the same run id closes it.
- Wire type `"submission"`; `to_json`/`from_json` arms; renders as nothing in
  `ahi session show` (intent bookkeeping, like checkpoints).
- **No `SCHEMA` bump (stays 1).** `Entry::from_json` already keeps unknown
  entry types whole as `Kind::Unknown`, so an older ahi reads a file with
  `submission` entries, preserves them in place, and shows them as "an entry
  this ahi does not know". No stored-record migration needed; no
  `MIGRATING.md` entry required on that ground.

Version bumps (published-member rule):

- `ahi-durable` 0.2.2 → 0.2.3; root pin `=0.2.3`; `Cargo.lock` refreshed.
- `ahi-agent` 0.3.2 → 0.3.3 (its manifest pins `ahi-durable =x.y.z` exactly,
  so the requirement moved); root pin `=0.3.3`.
- `scripts/check-published-members.sh` reports both as "not on crates.io yet;
  it will be published" — expected until the next release; no publish
  performed on this branch.

Harness rewiring (`src/runtime/harness.rs`):

- `submit` records `[Submission, operator Message]` in one `append_at`.
- Exactly-once lookup: settled via `find_turn(run_id)` (unchanged, also
  covers legacy sessions); interrupted via the stored intent entry and its
  prompt-message child — the prompt-text match hack is deleted.
- `resume()` classifies any intent without a closing `turn` (commit order),
  so queued-but-unrun submissions survive restarts too; tool-interruption and
  partial-answer classification now scan after the last closed turn as
  before.
- `UnfinishedTurn::InterruptedSubmission` gained `run_id`.

New tests: `submission_entries_round_trip_through_json` (schema round-trip),
`a_distinct_retried_submission_is_a_new_submission` (same prompt, new run id
= new submission), plus updated assertions carrying `run_id` in interrupted
classifications.

Verification at close: `cargo clippy --workspace --all-targets --all-features
--locked -- -D warnings` clean; fmt clean; `cargo test --workspace
--all-features --locked` 40/40 suites pass (600 lib tests, 7 runtime tests);
`RUSTDOCFLAGS="-D warnings" cargo doc` clean; doc-links clean; architecture
boundary tests pass; published-member script informational only.

Remaining for later slices: tool-loop step checkpoints (slice 3), TUI
default flip (slice 4), multiplayer wire (slice 5).

### Slice 3 — per-call durable intent and replay safety

Scope: every tool call records intent on disk before it runs, and recovery
classifies a cut-off call as rerunnable or report-interrupted from a
per-tool declaration.

Schema change (`ahi-durable` 0.2.3 → 0.2.4):

- New `Kind::ToolStarted { call_id, name }`: recorded immediately before one
  tool call runs, for every tool — the per-call counterpart of the batch's
  `calls` message. `CommandStarted` keeps its narrower meaning (after OS
  spawn, commands only); a command now produces both. No `SCHEMA` bump:
  older readers keep the kind whole via `Kind::Unknown`.

Contract change (`ahi-agent` 0.3.3 → 0.3.4):

- New `ResponseEvent::ToolStarted { call_id, tool }`, emitted immediately
  before every call runs (sequential and parallel-read paths both). Front
  ends record it; the service wire relays it; the service backend replays it
  on attach.

Declaration and wiring (main crate):

- `tools::replay_safe(tool)` — the ahi encoding of Pi Durable's
  `replay: "safe"`, next to the tool definitions. Pure reads and inspections
  are listed; every effectful tool defaults to never-rerun. Unlisted tools
  are never rerun: the safe default is report-interrupted.
- `tool_loop::run_round`/`finish_reads` emit `ToolStarted` before each call.
- TUI and service front ends record `Kind::ToolStarted`; the TUI shows
  "Running {tool} …" in the same live row a result later replaces.
- `runtime::resume` now classifies `ToolStarted`-without-result as
  `InterruptedToolCall { call_id, name, rerunnable }`, `rerunnable` from the
  declaration; a spawned command is never rerunnable.

Comparison with Pi Durable's model for the same feature set:

- **Intent before effect — same invariant, different granularity.** Pi
  Durable stores each tool call's intent as its own durable task before it
  runs; ahi stores the batch (`calls` message, since slice 0) and now the
  per-call start marker. ahi's entries are append-only facts rather than
  task state machines, so recovery derives the task state instead of
  reloading it.
- **Replay safety — declared, but derived where it can be.** Pi Durable asks
  each tool author to declare `replay: "safe"` free-form. ahi declares it
  once per builtin in `tools::replay_safe`, with a deny-by-default fallback.
  The overlap with the existing read-only/parallel classification is real
  but kept separate: concurrency safety and rerun safety are different
  concerns that happen to coincide for reads.
- **Rerun authorization — structural in ahi, memoized in Pi Durable.** Pi
  Durable reruns a safe tool after a crash and uses a durable `memo` so
  `beforeTool` hooks don't re-ask. ahi never re-runs anything without
  re-passing `tool_policy`: persisted session grants cover the case a hook
  memo covers, and approval-before-effect is re-verified, not remembered.
  This is why slice 3 needed no `ahi-policy` change, contrary to the earlier
  projection: the authorization question is answered by re-evaluation plus
  existing grants, not by a new declaration in the policy crate.
- **Model requests and compaction — covered and open.** The model-request
  boundary was already checkpointed (`TextCheckpoint` recovery data, partial
  answers never replay — Pi Durable's "partial answer stays marked as
  aborted"). Compaction-as-a-task has no ahi counterpart yet; ahi has no
  compaction at all. Deferred until a compaction slice exists to checkpoint.

New tests: `replay_safety_declares_reads_safe_and_effects_never`,
`tool_started_entries_round_trip_through_json`,
`replay_safety_decides_rerun_versus_report_interrupted`; the http and
service screen-backend behavior tests now expect the `ToolStarted` event and
the durable intent entry (6 entries per simple tool turn).

Verification at close: clippy `--workspace --all-targets --all-features
--locked -D warnings` clean; fmt clean; workspace tests 40/40 suites (603
lib tests, 10 runtime tests); rustdoc `-D warnings` clean; doc-links clean;
architecture boundary tests pass; published-member script informational.

Remaining for later slices: TUI default flip (slice 4), multiplayer wire
(slice 5), fork/compaction/handoff (slice 6, evidence-gated).

### Slice 4 — the TUI default flip

Scope: bare `ahi` runs the chat in-process over the durable store; the
session service becomes an opt-in embedder. The daemon no longer owns
truth — it holds the session's lock while clients attach.

CLI change (`src/cli/mod.rs`):

- New `--serve`: route turns through the session service on `--socket` (or
  the default socket), started when none answers — the old default, now
  opt-in.
- `--standalone` kept as a hidden deprecated no-op that warns; it is the
  default now. Exec keeps its own `--standalone` ("run in this process even
  when a server is live"), which is a different, still-correct meaning.
- `--no-history` help reworded: no effect with `--serve`/`--socket`/`--via`.

Engine selection (`src/tui/mod.rs`):

- Service engines are opt-in via `--serve`, `--socket`, or `--via`; the
  default is `Engine::Standalone`. `--via` is now always honored (it was
  previously ignored when `--standalone` was passed, which the flip makes
  unreachable). The non-Unix guard is preserved: without Unix sockets, only
  `--via` can serve.
- Follow-up in `program_resume/osc7577.rs`: terminal-resume of a standalone
  session passes no flag (the default); the record:false case still declines
  (nothing to resume).
- `serve.rs` platform error message updated to match the new default.

What deliberately did not change: `ahi serve` itself, the service wire,
exec's routing, and the record-on-disk behavior — both engines always
record through `ahi-durable`; the flip changes who initiates turns, never
where truth lives.

Comparison with Pi Durable's hosting model:

- **Embedder-first — now matched.** Pi Durable's TUI is one embedder over
  `Harness.open(storage)`; the process is not privileged. After this slice
  ahi's chat is the same shape: the default path opens the durable store
  in-process, and `ahi serve` is the optional embedder you choose for
  remote attach (`--via`) or multi-client scenarios. The old order — daemon
  as prerequisite, standalone as escape hatch — is inverted exactly as the
  post describes.
- **Storage as truth — already matched, now visible.** Both engines wrote
  the same `ahi-durable` record before this slice; what changed is that the
  default no longer routes effects through a second process. "One process
  owns a storage at a time" is enforced identically either way: the
  standalone chat holds the session's lock, the daemon holds it when
  serving, and `Store::hold` refuses a second holder.
- **Who defines the wire — still open (slice 5).** Pi Durable streams
  committed operations to any client; ahi's service wire remains a fixed
  protocol, reached only by explicit opt-in now. The multiplayer slice
  remains the remaining architectural delta.
- **Where ahi stays stricter.** Pi Durable's restart story reopens storage
  and calls `resume()`. ahi's default chat records durably and `--session`
  resumes, but the in-process chat does not yet call the runtime harness's
  `resume()` classification on startup — that wiring is the follow-up that
  makes the flip fully equivalent (unfinished work is already classified
  by `src/runtime` and rendered as the partial-turn notice).

New tests: `tui_standalone_is_the_quiet_default_and_the_flag_is_deprecated`
(piped `ahi tui` is silent and identical with and without the deprecated
flag, which warns). Existing TUI CLI tests unchanged and passing.

Verification at close: clippy `--workspace --all-targets --all-features
--locked -D warnings` clean; fmt clean; workspace tests 40/40 suites;
rustdoc `-D warnings` clean; doc-links clean; architecture boundary tests
pass.

## Invariants this does not touch

- Authorization before effects: model text and tool arguments still never
  create authority; every effect still passes `tool_policy` and, when
  required, an operator approval. Pi Durable's durable `memo` for approvals
  maps onto ahi's persisted approval records, not around them.
- `tests/architecture.rs` boundaries: the prototype lives in the main crate
  and only depends on `ahi-durable` and in-crate helpers; no new cross-module
  imports; no entries added to `KNOWN_MIGRATION_DEBT`.
- No unsafe outside the platform crates; no production `unwrap`.
- The prototype performs no model inference and touches no real
  `~/.config/ahi` or `~/.local/state/ahi`; tests use disposable fixture
  directories.
