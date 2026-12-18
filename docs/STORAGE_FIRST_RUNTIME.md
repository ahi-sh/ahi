# Storage-first execution in ahi

Design audit and implementation record, December 2026. All five stages are implemented in this checkout. Chat, exec and foreground children share one runtime. See [migration instructions](../MIGRATING.md#local-execution) before upgrading. The comparison below describes the two original revisions.

**Build the smallest complete local agent runtime first.** A chat, a headless turn and a local child each call the same Rust runtime directly. The running process owns execution. The session file holds the facts needed to resume. No session server, local RPC, background coordinator or remote adapter is required.

The rewrite started from main and retained the draft’s recovery cases. Each stage of the [rewrite](#rewrite-sequence) has an acceptance criterion. The [domain package plan](TOOLS_AND_IP_ARCHITECTURE.md#after-the-local-runtime) keeps IP, signal and HDL outside the rewrite. Plugin development starts only after the local runtime passes the [completion criteria](#when-the-foundation-is-complete).

The first complete workflow is small. Open a session, accept a prompt, ask a model, authorize and execute tools, commit the answer, exit and reopen by ID. Interrupt it at any step. The record must show what completed, what can safely continue and what needs inspection. Reopening a session alone must cause no inference or tool execution.

## What the comparison establishes

This audit compares [main at 85cafc1](https://github.com/ahi-sh/ahi/tree/85cafc1653db5c8b7b7647824187cce2accd0071) with [the four draft commits through 2a9ac22](https://github.com/ahi-sh/ahi/compare/85cafc1653db5c8b7b7647824187cce2accd0071...2a9ac22836b17e535eb8c13b86907e423e0dd86e). The [gist](https://gist.github.com/iancleary/3912c246fe700e5c7edf1ce52f4dae49) and [draft design](https://github.com/ahi-sh/ahi/blob/2a9ac22836b17e535eb8c13b86907e423e0dd86e/docs/PI_DURABLE_PATTERN.md) describe the same slices. The implementation log supersedes parts of the opening plan.

- **Pi coding agent** stores a local conversation tree. A parent link determines the selected history. ahi already has this foundation in [active_parent and path_to_root](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/crates/ahi-durable/src/store.rs#L465-L488). Keep it. See [Pi session format](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/session-format.md).
- **Pi Durable** adds an execution contract. It stores accepted inputs and task state, records intent before execution, and lets a new host resume from a consistent state. A client can obtain a view and follow changes. Borrow these semantics in synchronous Rust. See [the design article](https://earendil.com/posts/pi-durable/) and [the package contract](https://github.com/earendil-works/pi/blob/main/packages/durable/README.md).
- **ahi** already separates policy decisions, tool execution, display details, provider replay and effect accounting. Keep those distinctions. The missing link is a single component that can refuse to advance a turn when a required write fails.

### Where the draft falls short

| Priority | Evidence | Consequence |
| --- | --- | --- |
| Blocker | [Tool execution](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/agent/backend/tool_loop.rs#L300-L369) sends an event and runs. The [receiver](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/service/mod.rs#L1348-L1360) writes later. [The recorder](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/session/recorder.rs#L118-L144) latches failures. | A permitted file edit can succeed without a session record of the call. A second provider request can follow. Reproduced on both revisions. |
| Blocker | [append_at](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/crates/ahi-durable/src/store.rs#L320-L401) writes separate JSON lines and syncs only batches containing a turn or child task. It decodes UTF-8 before cutting the incomplete tail. | Cutting a file after the submission line exposed an intent without its prompt. Cutting a multibyte character made the file unreadable. A successful channel send also gives no power-loss guarantee. |
| Blocker | [Runtime::submit and settle](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/runtime/harness.rs#L102-L200) use one replaceable pending slot and ignore the saved digest on retry. | Submitting A then B and settling A's answer closed B. Retrying B with different text returned that answer. Both cases reproduced. The [service admission checks](https://github.com/ahi-sh/ahi/blob/85cafc1/src/service/mod.rs#L770-L846) are stronger. |
| High | [The TUI switch](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/tui/mod.rs#L77-L108) selects the existing standalone backend. [exec](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/exec.rs#L245-L265) still probes for a service by default. The prototype has no production caller of `Runtime::open`. | Recorded CLI traces contained `tool_started` but no `submission`. Standalone lacks service-side local delegation injection, live attach and the full turn ledger. The [piped CLI check](https://github.com/ahi-sh/ahi/blob/2a9ac22/tests/cli.rs) returns before interactive engine selection. |
| High | [Recovery](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/runtime/harness.rs#L282-L359) treats a tool start and command spawn as independent work. It scans only after the last closed turn for calls. | One interrupted command produced two reports. A close after cancellation can hide an unresolved effect. A proposed call without a start has no recovery state. |
| High | [Root selection](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/runtime/harness.rs#L242-L260) scans the directory and picks its oldest readable root. [Locks](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/crates/ahi-unix/src/lib.rs#L179-L203) cover one file on Unix and report success unconditionally on non-Unix. | An older import or a skipped corrupt file can change identity. Concurrent first opens can create different roots. A directory of independent ahi sessions is the wrong scope for a singleton. |
| Medium | [Snapshot and delivery](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/runtime/harness.rs#L207-L239) walk all entries and clone each entry for each watcher. [The projection](https://github.com/ahi-sh/ahi/blob/2a9ac22/src/runtime/view.rs#L46-L77) flattens branches and treats call messages as assistant answers. | A slow watcher can receive part of a batch. A late join can see a different transcript from [ahi's existing display and provider views](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/session/mod.rs#L79-L135). |

Eight draft harness tests passed. They exercise the prototype directly. The CLI fault case below exercised the path that runs actual tools.

### What to carry forward from each draft commit

| Draft | Keep | Change before adoption |
| --- | --- | --- |
| [Runtime prototype](https://github.com/ahi-sh/ahi/commit/1d59e44) | Open, submit and inspect as local operations | Put those operations on the existing session owner. Eliminate the prototype's independent pending state. |
| [Submission intent](https://github.com/ahi-sh/ahi/commit/4f596c3) | A client can look up a submission after a lost acknowledgement | Commit request identity and input together. Enforce the same conflict checks during and after a run. |
| [Call intent](https://github.com/ahi-sh/ahi/commit/4d879a5) | Separate logical dispatch from observed OS spawn. Default to no retry. | Use a verified storage receipt to release work. Derive progress events from the committed call state. |
| [Local TUI default](https://github.com/ahi-sh/ahi/commit/2a9ac22) | Direct local execution | Replace both engine choices with one local path in TUI and exec. Retire the routing flags. |

## Target design

```text
ahi tui             ahi exec             local child
   └───────────────────┼──────────────────────┘
               direct Rust calls
                       │
          one local owner per open session
            ├── agent          turn, approvals, cancellation
            ├── session        recording and recovery
            │   └── ahi-durable     session file and writer lock
            ├── ahi-policy     scoped authorization
            └── providers and built-in tools
```

**Keep the owner small.** Use one serialized decision path per session. Run slow provider work and approved tools outside it. Return typed completions to the owner. Never hold the session state mutex across network I/O, a tool run or an approval wait. Retain the writer lock for the lifetime of the owner. Different sessions can run concurrently. This lock cannot prevent two sessions from editing the same workspace.

The data model needs four kinds of information. Keep immutable messages on the conversation tree. Keep accepted submissions, generation attempts and call states addressable by ID. Keep the operator's current selection and child links outside provider history. Treat streamed text, spinners and terminal rows as replaceable views. Recovery reads the latest committed work state. It never plays UI events back through an executor.

Follow the [module boundaries](MODULE_STRUCTURE.md#dependency-rules). Keep turn transitions in `src/agent` and conversion to durable records in `src/session`. Keep HTTP and terminal types out of the transition logic. The [original local transport](https://github.com/ahi-sh/ahi/blob/85cafc1/src/service/client.rs#L224-L251) still built wire requests. The runtime now takes typed requests directly. Local channels carry approvals, progress and completion.

### Hosting and session identity

| Operator action | Proposed behavior |
| --- | --- |
| Start a new chat or exec turn | Create a new session in the selected state directory. No daemon startup, discovery or health check. Defer creation until a recorded input needs it. |
| Resume by ID | Open exactly that ID. Show the last committed state and unresolved work before any new inference. If busy, identify the conflict and offer a read-only view. Never silently change execution hosts. |
| Inspect an active session | A second process can inspect complete records read-only. It cannot truncate, approve, submit or cancel work in the owner. The owner alone reports confirmed progress while it runs. |
| Exit | Stop admitting work. Request cancellation, drain owned calls within a deadline, record unknown effects where necessary and release the lock. A stopped process makes no progress. |
| Request no history | Run the same transitions in memory. Disclose the absence of recovery. Reject a combination with resume before accepting sensitive input. |

Treat the existing [chat queue](CHAT_QUEUE.md) as editable drafts until dispatch. Preserve pause, reorder, selected skills and dispatch-time mode selection. If durable queueing is desired, make explicit acceptance persist the input separately from the transcript. Promote it only at dispatch. Do not put unsent drafts into model history or start paid work on reopen. Start with one active turn and a busy response for a second submission.

### Commit contract

Prefer **one versioned JSONL file per session** for the first implementation. The current bounded, portable session format, export tools and Rust dependencies make this the smallest change. Change the unit of recovery. Each complete frame holds a revision, previous revision, bounded typed changes and an integrity check. One frame can contain several related records. A valid prefix is the authority. Runtime indexes can always be rebuilt.

1. Validate the current revision and transition. Encode one complete transaction before appending. Read bytes to the last complete frame before decoding. Discard only a demonstrably incomplete tail under the writer lock. Report interior corruption and invalid complete frames.
2. Wait for the required storage acknowledgement before accepting input, releasing an effect, issuing dependent work or reporting completion. Sync these boundaries and new-file directory metadata. Keep token deltas and command output previews off this path. Publish committed revisions only after acknowledgement. Readers that require that guarantee must obtain a confirmed revision from the owner or wait for writer handoff. File visibility alone cannot prove a sync completed.
3. On an uncertain write or sync failure, stop scheduling, cancel outstanding work where possible, and return an explicit storage failure. Reopen and resolve the request by ID before deciding what happened. Never downgrade a recorded turn to memory-only operation.
4. Maintain request, active path and pending call indexes as commits arrive. Page transcript windows. The local view can refresh from a known revision if it misses a progress update. Stream tentative text separately. Defer catalogs and subscription infrastructure until measurements justify them.

A prefix log still costs a scan of the selected session. Evaluate SQLite with indexed submissions, calls and conversation heads if large-session reopen, memory, or atomic cross-conversation updates exceed measured budgets. It would simplify indexed recovery and concurrent readers at the cost of a new dependency and migration. It cannot make an external command atomic with its result. Avoid maintaining two authoritative stores. [Pi Durable's storage notes](https://github.com/earendil-works/pi/blob/main/packages/durable/README.md#storage) also distinguish process failure from power loss. Validate each supported platform before promising either guarantee.

## Keep ahi's tool model

A model round can propose many calls. **Persist the plan once, track each call separately, and return results in proposal order.** This retains the speed of grouped work and gives each effect a recovery decision.

### One recorded turn

1. **Accept.** Key a submission by session and request ID. Commit its prompt, immutable request fingerprint and run ID together. Include the workspace, requested mode, ordered skill selections, model settings and input content in the fingerprint. Resolve implicit settings once. A matching retry returns the stored pending state or exact terminal result. A changed request conflicts. Bind settlement to that run and the expected phase. An absent answer stays absent.
2. **Generate.** Commit the generation attempt and input revision before sending a provider request. Keep provider credentials out of storage. A text checkpoint is optional progress. An interrupted request can have incurred a charge even if it emitted zero tokens. Mark partial prose aborted. Require an explicit retry policy and a finite attempt budget.
3. **Plan.** Commit the assistant message, native replay information, and ordered call descriptors in one transaction. Identify each logical call by session, run, round and ordinal. Keep the provider call ID for protocol pairing. Give each execution attempt a separate number. Save enough bounded input to reconstruct an eligible retry, or classify it as requiring review.
4. **Authorize and dispatch.** Validate arguments and all targets. Retain [grouped approvals and typed AuthorizedCall values](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/agent/backend/tool_loop.rs#L262-L358). A denied or invalid call gets a result without a start. Commit dispatch intent for the authorized group before releasing work. The executor needs both current authorization and a confirmed intent. A stored approval is evidence only. [Session grants](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/crates/ahi-policy/src/grants.rs#L36-L37) live in memory. Recheck policy, trust, workspace identity and required approvals on recovery.
5. **Complete.** Persist each outcome with its effect evidence before dependent work. Group independent read results. Record command spawn as evidence on the same attempt. Publish one progress row per call. Preserve [model-facing content, display detail](../crates/ahi-durable/src/tool_presentation.rs) and the [effect ledger](../crates/ahi-durable/src/ledger.rs) separately. A failed or cancelled turn may still have changed files.
6. **Continue or close.** Build the next provider input from resolved exchanges in model order. Preserve [native replay and superseded-result folding](../src/agent/backend/protocol/replay.rs). Keep full permitted history available for inspection. Commit the final assistant message, result reference, usage, effects, status and active branch update together. Treat cancellation as a request until outstanding effects are accounted for or explicitly unknown.

For example, a model proposes two reads, an edit and another read. Run the first two concurrently. Commit their results and the authorized edit intent together when ready. Commit the edit outcome before starting the last read. If the process stops just after replacement, the file may already contain the new bytes. On reopen, compare the authorized target with recorded before and after hashes. Show the evidence and block dependent work if uncertain. Never apply the replacement a second time on the strength of a missing result.

### Recovery rules

| Last confirmed state | Action after reopen |
| --- | --- |
| Accepted or queued, no dispatch | Show pending work. Resume the same ID only when execution is authorized. |
| Planned, awaiting permission | Invalidate old approval prompts. Ask again if current policy requires it. An unattended ask cannot authorize execution. |
| Dispatched read without result | For a reviewed read implementation, reauthorize and record a fresh observation. A changed file can give a different answer. Never replace an already committed result. |
| Dispatched write, command, SSH call, restore or delegation without result | Report interrupted with unknown effects. Reconcile by reliable identity where possible. Block automatic repeats, including a model reissuing the uncertain action without resolution. |
| Recorded result, missing continuation | Reuse the result. Complete any missing sibling dispositions before constructing a valid provider exchange. |
| Settled, acknowledgement lost | Return that run's result. Do not search earlier turns for an answer. |

Keep scheduling and recovery separate in exhaustive matches on the existing typed tool and prepared operation. A name-based allowlist is too coarse. `workspace_checkpoint` can list or restore. [Structural search](../src/tools/structural_search.rs) can start an external analyzer. Default new operations to serial execution and no automatic retry until reviewed.

### Capabilities worth retaining

- **Discovery and bounded reads.** Keep `inspect_repo`, `inspect_source`, `git_inspect`, symbol lookup, file slices, grouped `read_file` calls and scoped search. Preserve build evidence. Advertise applicable capabilities under policy. Avoid putting every schema on every request.
- **Edits with evidence.** Keep preview, dry run, prevalidation, multi-hunk edits and hash checks. [edit_files](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/tools/edit_files.rs#L445-L525) replaces paths individually and attempts rollback on handled failures. Its [undo snapshots](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/tools/checkpoint.rs#L47-L85) are bounded and volatile. Persist before and after evidence for each path. Do not promise crash-atomic multi-file edits. Keep undo data private, bounded and separate from the model transcript.
- **Local children.** Give each child its own session, a durable parent task link, a permission ceiling and fresh admission. Reserve a stable child ID in the parent before launch. A retry finds the same child and run. Repair a missing parent summary from the child result. The parent process owns local child execution. Keep terminal hosting separate. A terminal transcript cannot prove completion.
- **Limits and audit.** Keep path confinement, mode rules, explicit skills, capped outputs, process cancellation, per-turn deadlines and provider request-size checks. Apply the same recording contract to explicit skill loads before inference. Leave precommit, container launching and terminal control outside the runtime migration.

## What to make faster

### Measured on the draft

Optimized Rust build on macOS arm64. Synthetic local data, warm filesystem cache. Medians below exclude one warm-up. These measurements compare paths inside the draft. They do not measure Pi, live inference or the benefit of removing a daemon.

**Open a specific session without listing the directory.** A small selected session had one settled turn. Each unrelated session contained 16 checkpoints of 32 KiB. Each path ran 21 times. Timing ended when the owner was obtained.

| Unrelated files | Draft root discovery median | Direct `Store::hold(id)` median |
| ---: | ---: | ---: |
| 0 | 0.101 ms | 0.058 ms |
| 16 | 2.394 ms | 0.069 ms |
| 128 | 16.174 ms | 0.081 ms |

This regression belongs to the prototype's root lookup. The existing store already has the faster primitive. A separate 17.4 MB session with 1,024 settled turns and 8 KiB answers took 11.61 ms to open through the prototype and 0.57 ms to project in memory. Measure large and cold sessions before adding a database. Avoid duplicating answers in both the final message and the result document.

**Reduce provider turns first.** A scripted Chat Completions endpoint served the release binary through `ahi exec --standalone`. Eight files each contained a unique marker and 1 KiB of padding. Every final request contained all eight markers. There were 21 measured processes per case, with rotating order and fresh state. The interval runs from receipt of the first request to receipt of the last. Bytes are cumulative HTTP request bodies for the warm-up example.

| Eight small reads | Requests | Body bytes | Median interval | Median process time |
| --- | ---: | ---: | ---: | ---: |
| Eight serial rounds | 9 | 88,830 | 2.696 ms | 19.49 ms |
| Eight calls in one round | 2 | 19,383 | 0.649 ms | 16.76 ms |
| One `read_files` call | 2 | 18,627 | 0.610 ms | 16.68 ms |

The important difference is seven fewer provider round trips. The two grouped variants were close on small files. Current models receive `read_file` only for these reads. Group independent calls in one response to retain per-file checks and concurrent execution. See [choosing searches and reads](MODEL_CONTEXT.md#choosing-searches-and-reads). The fixture prescribed the calls. It cannot show how often a model will select them.

**Keep concurrent reads.** The repository's [existing benchmark](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/agent/backend/http/tests.rs#L2571-L2639) requests the first line of eight 4 MiB files. Three-run medians were 7.08 ms sequential and 1.24 ms grouped. It measures the tool loop alone. [read_file](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/tools/read_file.rs#L63-L119) scans through EOF for validation and line counts even for one line. [read_files](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/tools/read_file.rs#L278-L340) visits files serially.

### Optimization order and success criteria

1. **Avoid extra calls.** Track provider requests, input bytes, successful task completion and cost per completed task. Compare one-round discovery, multi-file reads and edit previews against serial calls. Keep output budgets and evidence quality constant.
2. **Remove repeated scans.** Open by ID. Update indexes incrementally. Reuse verified line offsets for repeated reads only when file identity and content are valid. Preserve whole-file validation and totals or specify a different paging contract. Measure first page, later pages and a changed file.
3. **Bound work per round.** Use one concurrency budget across tools and their internal scans. Benchmark a rolling read queue against [fixed chunks](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/agent/backend/tool_loop.rs#L321-L357) with one slow analyzer and many fast reads. Publish progress on completion, restore model order at the barrier, and never move a read across a write.
4. **Keep persistence off the rendering path.** Count durable flushes per read group and effect, bytes per result, queue lag and p95 commit time. Combine related transitions when safe. Never acknowledge a mutation before its required commit. Measure transcript paging, slow subscribers and time to first usable frame.
5. **Profile request construction.** The [provider loop](https://github.com/ahi-sh/ahi/blob/85cafc1653db5c8b7b7647824187cce2accd0071/src/agent/backend/http.rs#L376-L449) builds the next request from history on each round. Measure encoding cost and prefix reuse before caching unchanged parts. Invalidate on branch, tool, model, policy and instruction changes. Verify all three protocols and keep exact final size checks.

Measure cold and warm local start, first useful frame, resume and first request separately. Include a 64 MiB history, many unrelated sessions, mixed reads and writes, denied calls, and concurrent children. Report distributions and peak memory. The data above cannot justify a process-startup or end-to-end latency claim.

## Rewrite sequence

The transition kept existing service callers until the local runtime could take over their work. Stage 5 removed the transport and its commands.

### 1. Make a recorded edit safe

**Implemented and [verified with local exec](#verification-evidence-and-next-checks).** The recorder synchronizes the prompt before the first provider request. The [tool loop](../src/agent/backend/tool_loop.rs) sends a confirmation request through the ordered event channel. It waits for the [recorder](../src/session/recorder.rs) to confirm the proposed batch before asking for approval or executing tools. It checks again after operator input, after each serial result and after each parallel read group. A failed confirmation or a lost reply stops the loop. Explicit unrecorded chat bypasses this exchange.

This is a transitional mechanism for the existing engines. The local owner can eventually obtain a commit result directly from the store. A proposal for a batch cannot prove which individual calls started after a crash.

### 2. Establish the durable session boundary

**Implemented in [ahi-durable](../crates/ahi-durable/README.md).** The active file stays at `sessions/<id>.jsonl` so existing tooling has one lookup path. Conversion preserves the original under `sessions/v1/`. A schema 2 header causes older binaries to refuse the active file. See [migration and rollback](../MIGRATING.md#session-transactions).

The [transaction reader](../crates/ahi-durable/src/transaction.rs) tracks the last complete revision. A transaction can span multiple lines. All of its lines must be present, ordered and intact before the revision advances. An operator entry includes its run ID, prompt digest and execution settings. The final assistant segment and turn result share a revision. The runtime saves the exact capped result, including text from before tool calls and truncation state. This duplicates at most 64 KiB of answer text per turn. It avoids reconstructing a different answer after restart.

| Request on the same session | Current behavior |
| --- | --- |
| Same run and input while running | A connected client can follow the run. A competing local process cannot acquire the writer. An outstanding approval stays with its owner. |
| Same run and input after settlement | Return the stored document. No provider or tool call occurs. |
| Changed input or different run during execution | Refuse the conflict. Preserve the admitted work. |
| Writer died before settlement | Retain the pending request. A matching retry reports a session failure and unknown effects. Another submission cannot displace it. |
| Session has a writer | Another process can inspect or export complete revisions. A second writer or competing import fails. |

The [request checks](../src/agent/runtime/admission.rs) compare the prompt, resolved workspace, execution mode, ordered skills, model, reasoning level and execution settings. A retry can omit the original policy path or thinking override. An explicit change conflicts. A session model switch also causes a conservative conflict on resubmission. The stored result remains accessible by run ID. An old session without a recorded request has limited replay information.

Run `ahi session show <id>` before deciding how to recover. It shows unfinished runs and calls without paired results. A command start is evidence on the same call. A cancellation does not erase this evidence. Inspect the workspace and any external effects. Use a new session for further work after an interruption. No automatic continuation, approval replay or inference occurs. The detailed retry rules above remain a design for later runtime work.

### 3. Give local exec one complete turn

**Implemented for [exec](../src/exec.rs) and headless runs.** Both call [Runtime::execute](../src/agent/runtime/mod.rs) with a typed request. The runtime takes the session writer, checks the selected model and resolves run identity under that lock. [Admission](../src/agent/runtime/admission.rs) checks settings, workspace, policy, skill IDs and session limits. A settled retry returns before provider setup. A new run commits its submission before work starts.

The [turn owner](../src/agent/runtime/turn.rs) handles approvals, deadlines, cancellation, the effect ledger and settlement. Local exec receives tool progress, approval requests and the final document directly. It does not subscribe to serialized session entries.

The [iteration loop](../src/agent/backend/iteration.rs) loads explicit skills before inference and passes model calls through the same ordered tool loop. Commands and edits wait for confirmation. Independent reads can share a barrier. After request serialization, the [HTTP adapter](../src/agent/backend/http.rs) waits for a synchronized `provider_attempt` before dispatch. Each entry identifies the run, ordinal and previous input through its parent. It excludes credentials and provider payloads. A transport reconnect or credential renewal within that generation does not create another ordinal. A crash or cancellation between recording and transmission can leave an attempt with no corresponding provider request.

The [local exec check](../.agents/skills/verify-live-harness/scripts/verify_local_exec.py) placed a listener on the default service socket. The old binary contacted it. The new binary left it untouched, read two files, made one permitted edit, refused one prohibited edit and denied an unattended approval. Both provider requests arrived after their attempt records. After loss of the result file, an identical retry restored the document with zero additional requests, unchanged session bytes and no second edit. Both feature configurations passed. See the [repeatable procedure](../.agents/skills/verify-live-harness/SKILL.md#session-recording-failures).

### 4. Move chat and local children onto that path

**Implemented in [ChatSession](../src/agent/runtime/chat.rs) and [child admission](../src/agent/runtime/children.rs).** The screen submits prompts and handles display and approval input. The runtime chooses the active branch, records provider and tool exchanges, and settles the turn before reporting completion. Queue entries stay editable until dispatch. Reopening takes the writer lock and reads saved messages without starting inference. No-history chat uses the same turn loop with the recorder disabled. It cannot resume a file or delegate a recorded child.

The parent waits for each local child. The child uses a separate writer, the same workspace and a narrower policy. A follow-up needs a matching parent, child ID, profile and resolved prior outcome. On interruption, inspect both histories. Direct execution against the child ID is refused. See the [workspace rule](../README.md#local-child-sessions).

The [terminal checks](../scripts/smoke-model-picker.py) compared TUI and exec results, checked policy revocation on reopen, denied a second writer, and cancelled a running command. The [child checks](../.agents/skills/verify-live-harness/scripts/verify_local_children.py) exercised policy changes, unattended approval, cancellation and interruption. No live provider is needed.

### 5. Delete the session service

**Implemented.** The [command parser](../src/cli/mod.rs) exposes only local session operations. Each caller owns a runtime for the lifetime of the operation. The writer lock protects admission, tool recording and settlement. A child update reaches the screen after its parent record commits.

| Removed | Current behavior |
| --- | --- |
| `ahi serve` including start, stop and version, `ahi connect`, `ahi version protocol` | Keep release version reporting and `ahi session list/show/export/import`. |
| Session `--socket`, `--via`, `--standalone`, implicit socket discovery, startup checks and reconnect | Keep `ahi`, `ahi tui`, `ahi exec`, `--session`, `--state-dir` and terminal resume by session ID. Reject obsolete routing options. Never execute a remote request locally by accident. |
| `src/serve.rs`, `src/service/`, `src/agent/backend/service.rs`, wire dispatch and subscription handlers | Keep local supervision and a single writer in the runtime. Remove service-only imports, configuration, diagnostics and protocol version checks. |
| `AHI_DELEGATE_VIA`, `AHI_DELEGATE_REX_SERVER`, remote session delegation, cross-process approval and live steering | Reject obsolete connector configuration for delegation. Do not reinterpret a remote worker label as a local grant. Preserve independent policy-gated SSH commands and model provider connections. |
| Service-mediated Rex launch, claim and follow-up | Preserve operator terminal control, child history and lineage. Defer detached agent supervision. Do not silently downgrade an existing detached request to an in-process child. |

Use the [old binary to retire any running service](../MIGRATING.md#local-execution). The new binary does not touch its socket or stop other processes. Use [workspace delegation](../README.md#local-child-sessions) only for tasks that may run in the same checkout.

The [terminal probe](../scripts/smoke-model-picker.py) exercised the old socket location when absent, stale and listening. The listener received no connection. [CLI checks](../tests/exec.rs) reject retired commands and flags before session creation. They also check that stale connector settings cannot start a local child. The [local turn model](../specs/README.md) describes the writer and cancellation rules. The [seeded simulation](../tests/dst.rs) checks interruption and writer handoff.

## When the foundation is complete

Repeat the [local workflow checks](../.agents/skills/verify-live-harness/SKILL.md#local-chat-and-child-sessions) on a build without domain packages. Keep the full workspace checks to catch regressions in the existing distribution.

```sh
cargo build --locked --no-default-features --bin ahi
just check-features
just check-arch
just check
```

Use disposable state and scripted loopback model replies for execution checks. Compare the [performance baselines](#measured-on-the-draft) under the same workload. Report cold start, time to first usable frame, grouped read latency, request count, storage flushes and resume cost independently. A faster run that skips an approval or loses a record fails.

Only then evaluate [fast tool extensions](TOOLS_AND_IP_ARCHITECTURE.md#after-the-local-runtime). Defer persistent queues, multiplayer, remote adapters, fork navigation, background compaction and a second storage engine. None is required to close and reopen a correct local turn.

## Verification evidence and next checks

Both revisions were built from clean Git archives with locked, offline dependencies. In the control run, an approved `edit_file` changed one disposable file and the turn closed. In the fault run, the loopback fixture appended a blank line to the disposable session immediately before returning the first tool call. This triggered the writer length check. On **both revisions**, the edit ran, the provider received two requests and exec returned exit 0 with `status=ok` and `recording_error`. Only the header and operator message remained as session records. Policy allowed the edit. The failure was in persistence ordering.

The [recording check](../.agents/skills/verify-live-harness/scripts/verify_recording.py) repeats the conflict with two sequential edits and adds a file size limit that interrupts the first result write. The updated local binary produced these outcomes.

| Case | File after exit | Provider requests | Exit | Effects |
| --- | --- | ---: | ---: | --- |
| Control | Both edits | 2 | 0 | `some` |
| First attempt write fails | Unchanged | 0 | 7 | `none` |
| Conflict before dispatch | Unchanged | 1 | 7 | `none` |
| First result write fails | First edit only | 1 | 7 | `unknown` |

All three failures returned a session error and left the turn open on disk. The same checks passed with all features enabled and with default features disabled. Inspect the workspace before deciding what to retry.

Before service removal, a manual terminal check injected the same length conflict before a write in both standalone and service chat. Both displayed the failure, left the target absent and stopped after one provider request. A separate check disconnected the provider after a successful write. Neither engine repeated the write on blank Enter or resume.

Run these checks from the draft source tree. The harness test filter is specific to the draft.

```sh
cargo build --release --locked --offline --lib --bin ahi
cargo test --release --locked --offline --all-features --lib runtime::harness::tests
cargo test --release --locked --offline --all-features --lib measure_parallel_read_batch -- --ignored --nocapture
```

The [offline recovery check](../.agents/skills/verify-live-harness/scripts/verify_recovery.py) killed a standalone process during its first provider request and again during the request after a real edit. Reopening and retrying produced no extra requests. The edit remained on disk in the second case. A competing process could inspect the file and could not acquire the writer. Export and import preserved settled and interrupted outcomes. The check also covered a torn multibyte character, a cut between complete lines, a changed interior record, and schema 1 migration with an unknown entry.

A separate local check cut a two-entry terminal transaction at all 491 byte offsets. Each incomplete prefix left the run pending. A mismatched run, wrong parent, duplicate settlement and stale file descriptor all failed. The terminal checks covered cancellation, interruption, legacy tool details and resume in both engines. See the [verification procedure](../.agents/skills/verify-live-harness/SKILL.md#session-recording-failures).

These results cover local process failure on macOS. Windows locking, network filesystems, actual device sync failures and power loss remain unverified. No live model was used.

## Measure input cache reuse

Run `ahi session show <id>` to see each turn's cached input tokens, total
measured input tokens and coverage. For example, `input cache 80/100 tokens
(80.0%), 2/4 attempts measured` means two logical provider requests reported
usable counts. Only those requests contribute to the ratio.

`ahi exec --format json` and recorded turn results expose the same data in
`input_cache`. The `fraction` field divides summed `cached_input_tokens` by
summed `input_tokens`. The existing `usage` field keeps the last usage event.
For each recorded provider attempt, ahi counts only the final usage report.
An explicit zero counts as measured. Missing counts, cached counts above input
and totals that would overflow are excluded. Token totals are null without
measurements. The fraction is null without positive measured input. Older
turns and turns without recorded attempts omit the aggregate.
