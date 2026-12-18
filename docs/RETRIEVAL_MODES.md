# Retrieval modes experiment

Start with `locate` for a fact near a known marker. Give `search_files` a
file glob when the task identifies the file type. Group independent
`read_file` calls when the task needs the full contents of known files.

Perplexity's [intelligence architecture article](https://www.perplexity.ai/en-GB/hub/blog/intelligence-architecture)
suggests reducing model handoffs and loading less information up front.
This experiment separates three choices in ahi. It varies the number of
rounds, the tools available to the model and the evidence returned by a call.

## Try the modes

Review the [example policy](../examples/modes/retrieval.yaml). In a disposable
workspace with a `records/` directory and no existing policy, save it as
`ahi.modes.yaml`. Select a mode with `/mode` in chat. For `ahi exec`, set
`default_mode` in the example. All three modes restrict reads to `records/`.
None grants writes, commands or delegation. A mode change changes permissions.

| Mode | Available tools | When to try it | Bytes for four grouped reads |
| --- | --- | --- | ---: |
| known | read_file | Paths supplied, full text needed | 9,775 |
| locate | known plus search_files | Marker or pattern supplied | 12,601 |
| explore | locate plus list_dir and find_files | Directory structure unknown | 15,305 |

The same four reads took two requests in each mode. The difference includes
both schemas and mode-specific instructions. The fixture supplies the paths,
so it cannot measure the benefit of discovery on an unfamiliar tree.

## Reproduce offline

From the repository root, with Python 3.10 or later and loopback access, run

```sh
cargo build --locked --bin ahi
uv run --offline --no-project .agents/skills/verify-live-harness/scripts/verify_read_strategy.py \
  --binary target/debug/ahi --compare-modes
```

The fixture runs the local binary with disposable state. A scripted Chat
Completions server extracts four station codes from actual tool results.
The probe checks the answer, advertised tools, denied reads outside
`records/`, denied search in `known`, and the number of unrelated results.
It sums outgoing JSON request body bytes, including repeated history.
Absolute sizes can change with paths and builds. No model chooses a tool.
These measurements establish neither answer quality on other tasks nor
inference cost, latency or cache hits.

Under the legacy read and search policy, serial reads took five requests
and 31,885 bytes. Grouping them took two requests and 12,601 bytes.
Batching avoided three model round trips without a new tool.

Under `locate`, each plan took two requests. Each INI file has a 1 KiB
comment, a blank line, a marker and a code. Extra markers in `notes.txt`
have a 256-character comment above them and no code below them.

| Extra markers | Grouped reads | Search ±1 line | INI glob ±1 line | INI glob ±2 lines |
| ---: | ---: | ---: | ---: | ---: |
| 0 | 12,601 | 8,113 | 8,132 | 9,176 |
| 8 | 12,601 | 10,720 | 8,132 | 9,176 |
| 32 | 12,601 | 18,568 | 8,132 | 9,176 |

The glob cost 19 bytes on clean input and excluded every extra marker.
One line sufficed because the code always followed the marker immediately.
Keep the existing two-line guidance until a fixture varies that distance.

## Extract before clipping

The second fixture puts 120 irrelevant markers in each INI file. Each
useful marker precedes a code after 4,096 padding characters. Both plans
use one authorized search, an INI glob and one line of context.

| Plan | Codes visible | Request bytes |
| --- | ---: | ---: |
| Display up to 500 matching lines | 0 of 4 | 34,994 |
| [Extract](SOURCE_SEARCH.md#extract-values-near-a-marker) up to four codes | 4 of 4 | 8,003 |

The scanner processes complete source lines within its read budgets.
Only the selected text goes to the model. No raw result store or second
read is necessary. The extra schema field costs 198 bytes per request
advertising search in this fixture, even when unused. For short lines
with little noise, ordinary search can be cheaper.

## Preserve the request prefix

The fixture compares each request's tools and earlier messages with the
previous request. A repeated-read hint used to disappear on the following
round. Keeping it in place costs 144 extra bytes per subsequent request
in this fixture. A separate HTTP test checks 13 successive requests.
The [budget fallback](MODEL_CONTEXT.md#repeated-retrieval-in-one-turn)
can still shorten the prefix. The fixture verifies that no call disappears.

Measure provider-reported cached input and elapsed time on authorized
sessions before changing polling. A synchronous command can run without
additional inference. A fixed timer could add paid requests even when
the provider reuses no input.

## Next experiments

1. **Tool discovery.** Compare `explore` with a small catalog that returns
   descriptions of already authorized tools on demand. Include unknown
   filenames. Count discovery requests and total bytes through the answer.
   Reject the design if it exposes a denied tool or loses evidence.
2. **Bounded composition.** Try a read-only search followed by line ranges
   derived from matches in one round. Compare with two ordinary rounds on
   variable-distance records. Authorize and record each read separately.
   Test denied paths, truncation and cancellation before adding a runtime.
3. **Result reuse.** Try a session-local handle for a bounded search result.
   Request slices twice, then change the file or revoke access. Check for
   stale evidence and denied access before measuring bytes saved on rereads.

## Prepare a context view while work continues

Run the [offline experiment](../src/agent/backend/protocol/replay/prepared_view.rs)
with the three provider encoders.

```sh
cargo test --locked --lib prepared_view -- --nocapture
```

The fixture uses 70% of ahi's 64 KiB paired tool-result threshold as a
preparation trigger. This measures replay bytes, not model context capacity.
Two identical 24 KiB reads cross the preparation trigger. A worker prepares
a replacement for the older result. The foreground adds an assistant update
and a new user constraint. The next invocation can use the prepared prefix
and both new messages. A changed snapshot invalidates the replacement.

| Serialized request | Before preparation | With prepared view |
| --- | ---: | ---: |
| Chat Completions | 50,186 | 25,724 |
| Responses | 50,125 | 25,663 |
| Anthropic Messages | 50,222 | 25,760 |

These numbers cover one foreground request on duplicate-heavy input. The
worker runs local replay logic. A separate test step appends summarization
instructions to a copy and checks that removing the appended item restores
the original request fields. No summary request is sent. The test measures
neither provider cache reuse nor the cost or quality of a generated summary.

The second case adds a changed read before injection. If the worker is
pending at the threshold, the fixture waits for it. All three encoders keep
both versions, including after another revision pushes the prepared view
over the threshold again. Production replay now requires identical arguments
and identical successful output for a repeated `read_file` to replace an
earlier result. Existing rules for explicit edits and other tools still apply.
Keeping changed evidence can increase request size.

## Measure repeated searches

Save a debug binary from the parent of the context manager change.
Build the candidate with the same toolchain and features. Run the
[loopback benchmark](../.agents/skills/verify-live-harness/scripts/verify_context_manager.py)
from the repository root. Substitute the saved binary path below.

```sh
cargo build --locked --bin ahi
python3 -B .agents/skills/verify-live-harness/scripts/verify_context_manager.py \
  --binary target/debug/ahi --baseline /path/to/saved/ahi --rounds 32
```

The baseline was `ab70dbf`. Every round runs the same search and returns
180 lines. The scripted provider resolves an explicit reference to the
first result. The fixture checks the recovered value, each call ID, the
complete message prefix, stable schemas and each original recorded result.

| Searches | Total request bytes before | Total after | Reduction | Final request before | Final after |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 16 | 5,590,891 | 750,931 | 7.45× | 655,181 | 50,186 |
| 32 | 21,621,227 | 1,616,059 | 13.38× | 1,307,821 | 57,498 |

Both runs preserved every prior message prefix. In one debug run the
16-search case took 426 ms before and 936 ms after. The 32-search case
took 990 ms before and 519 ms after. These local timings include process
startup, disk writes and the simulated provider. They do not establish
a speedup. The byte reductions apply to highly repetitive searches.
Distinct results may yield no savings. A real model may interpret
references differently. The fixture reports no cached tokens. Use
[measured cache coverage](STORAGE_FIRST_RUNTIME.md#measure-input-cache-reuse)
to evaluate a recorded turn.
