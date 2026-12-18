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
| locate | known plus search_files | Marker or pattern supplied | 12,205 |
| explore | locate plus list_dir and find_files | Directory structure unknown | 14,909 |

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
and 30,895 bytes. Grouping them took two requests and 12,205 bytes.
Batching avoided three model round trips without a new tool.

Under `locate`, each plan took two requests. Each INI file has a 1 KiB
comment, a blank line, a marker and a code. Extra markers in `notes.txt`
have a 256-character comment above them and no code below them.

| Extra markers | Grouped reads | Search ±1 line | INI glob ±1 line | INI glob ±2 lines |
| ---: | ---: | ---: | ---: | ---: |
| 0 | 12,205 | 7,717 | 7,736 | 8,780 |
| 8 | 12,205 | 10,324 | 7,736 | 8,780 |
| 32 | 12,205 | 18,172 | 7,736 | 8,780 |

The glob cost 19 bytes on clean input and excluded every extra marker.
One line sufficed because the code always followed the marker immediately.
Keep the existing two-line guidance until a fixture varies that distance.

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
