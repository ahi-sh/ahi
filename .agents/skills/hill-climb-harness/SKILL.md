---
name: hill-climb-harness
description: Improve ahi through controlled, repeated comparisons of prompts, tool selection, retrieval, or request settings. Use for a harness hill climb, a before-and-after benchmark, or a clean Pi control. Start offline.
---

# Hill-climb the ahi harness

Run the experiment outside the conversations being measured. A skill load, repository instructions or a reused session can change the prompt and the tool catalog. Use synthetic workspaces and disposable client state. Keep the experiment log outside Git.

## Choose one comparison

| Question | Change | Hold fixed |
| --- | --- | --- |
| Does a harness edit help? | One change in the candidate ahi build | Model, route, recipe, effort, task, policy and grader |
| Does a request setting help? | One supported effort or sampling value | Binaries, serving configuration and tasks |
| How does ahi compare with Pi? | Client and its native prompt and tools | Task, allowed effects, model and grader |

For a client comparison, measure startup defaults separately from matched settings. For a serving change, use a fixed client and a separate server experiment. Do not edit or deploy a server recipe from a harness trial.

Write the hypothesis, primary metric, minimum worthwhile gain, regression criteria, held-out task and stopping budget before measuring. For example, try one change to search guidance. Require at least 10% fewer requests on the same correctly answered tasks, no lost passes and no new tool errors or effects. Include a task that needs a second read to catch premature stopping.

## Establish the control offline

From the ahi repository root, build the unchanged control before editing. Preserve the binary so a later build cannot replace it. Use identical toolchains, features and build profiles. Record source revisions, any uncommitted differences and binary hashes.

```sh
umask 077
RUN=$(mktemp -d)
cargo build --offline --locked --bin ahi
cp target/debug/ahi "$RUN/control"
git rev-parse HEAD > "$RUN/control.rev"
```

After the single change, rebuild and save `$RUN/candidate` and `$RUN/candidate.rev` the same way. For retrieval changes, run these repository checks on both builds. They require a POSIX host, local listeners and Python 3.10+.

```sh
CHECKS=.agents/skills/verify-live-harness/scripts
(
  set -e
  for arm in control candidate; do
    uv run --offline --no-project "$CHECKS/verify_local_exec.py" \
      --binary "$RUN/$arm" > "$RUN/$arm-exec.log"
    uv run --offline --no-project "$CHECKS/verify_read_strategy.py" \
      --binary "$RUN/$arm" > "$RUN/$arm-reads.log"
  done
)
```

Check both logs for each build. Stop on a missing or failed check. Inspect denials, effects and replay before interpreting request sizes. Four serial reads require five requests in this fixture. Grouped reads and a search with context each require two. Scripted calls prove mechanics and payload costs. They cannot show which calls a model would choose.

If an authorized benchmark checkout is available, read its runner help and use a fresh output path for each block. The following commands are offline. Set `BENCHMARKS` to that checkout and `MODEL` to an exact ID from its reviewed plan.

```sh
uv run --offline --no-project "$BENCHMARKS/compare_retrieval.py" --suite projects \
  --before "$RUN/control" --before-revision "$(cat "$RUN/control.rev")" \
  --after "$RUN/candidate" --after-revision "$(cat "$RUN/candidate.rev")" \
  --output "$RUN/projects.jsonl"
uv run --offline --no-project "$BENCHMARKS/hill_climb.py" --model "$MODEL" --native
uv run --offline --no-project "$BENCHMARKS/hill_climb.py" --model "$MODEL" --steps 1
```

The first command rehearses two ahi builds. Inspect the JSONL with `uv run --offline --no-project "$BENCHMARKS/summarize.py" "$RUN/projects.jsonl"`. The runner alternates order across tasks. On the second pass swap both binary paths and revision labels, use a new output file and group by executable hash. Repeat the pair for replication.

The other commands print plans. Each takes one ahi binary. In the matched plan, the candidate is a request setting. To rehearse, add `--rehearse --ahi "$RUN/control" --pi "$(command -v pi)" --out "$RUN/control-native"` to the native plan. To compare the changed build against Pi, repeat with `$RUN/candidate` and a new output directory. Apply the same procedure to the matched plan with separate outputs.

Pi requires macOS sandboxing, a Node installation of Pi, rg and fd for this runner. Keep extensions, skills and personal settings out of both clients. If these resources are unavailable, report the local checks and the proposed comparison.

## Compare task performance

For a fixed comparison, use `uv run --offline --no-project "$BENCHMARKS/performance.py"` when that runner is available. Read its plan before execution. Nine tasks, four efforts, six repetitions with alternating client order and two clients cost 432 turns per model. Restrict the plan with repeatable `--case`, `--level` and `--model` options. Use `--rehearse` with the same binary and output arguments as the Pi control above. Recover reports without inference using `--report-only "$RUN/experiment" --out "$RUN/recovered"` on an existing experiment directory.

Inspect Pi-only passes before speed. For each model, task and effort use the median of within-block ahi minus Pi times on pairs where both passed. Check extra tool rounds and bytes before attributing a difference to the client. Gateway time includes network and queuing. Compare a single ahi change against the same Pi build with an unchanged plan. Keep scripted and incomplete runs out of performance claims.

## Verify engineering work and output format separately

For implementation tasks, use the benchmark checkout's `ENGINEERING.md`. On macOS with the required toolchains, qualify original and repaired programs, then exercise each client's real edit tools with scripted responses.

```sh
uv run --offline --no-project "$BENCHMARKS/engineering_verification.py"
uv run --offline --no-project "$BENCHMARKS/engineering.py" --rehearse \
  --model "$MODEL" --level high --ahi "$RUN/candidate" --pi "$(command -v pi)" \
  --out "$RUN/engineering"
```

Keep acceptance inputs, expected outputs and reference repairs outside the client workspace. Require the independent checks to pass. Stop on failed controls, a scope violation or an unavailable sandbox. A complete comparison across three tasks, four levels, two clients and two blocks requires 48 turns per model. Count elapsed time from client launch through verification. Report attempts, passes, total seconds divided by passes and paired times on joint passes. Zero passes has no time estimate.

For exact-answer tasks, preserve strict grading. Record empty finals, fenced JSON and arrays embedded in prose separately. Check whether a wrapped array matches the entire key. Keep invalid responses failed. Read the benchmark checkout's `DIAGNOSTICS.md` for observable serving metrics. Separate first HTTP byte from first generated token. Keep unsupported counters unknown.

## Measure decisions

- External discovery and live inference each need explicit authorization. Confirm the endpoint, model IDs, allowed data, turn count and request, token and time budgets. Each continuation can incur another charge. Count warmups and retries. Stop at rehearsal if required limits cannot be enforced. The uv offline option only governs dependency resolution.
- Six cases, two clients and two blocks cost 24 native turns per model. A matched setting proposal brackets the candidate with two controls, for 72 turns per model. A single two-build pass over six cases costs 12 turns per model. Count repetitions separately. Never count scripted turns as live observations.
- Record the selected level, actual outgoing field on every request and qualified recipe mapping. An omitted effort delegates to the server. Off may require explicit `none`. Do not score aliases as distinct settings. Stop a matched comparison on a mismatch. Preserve omissions in the native control.
- Run control → candidate → control per case in fresh sessions. Repeat the block with task order reversed and alternate client order. For a paired runner use the reversed passes above. A single pair cannot measure drift. Keep concurrency, cache policy and output limits comparable.
- Append each attempt to a private ledger with block, case, arm, revisions, settings, pass or failure, requests, tool groups, bytes, reported usage, elapsed time and effects. Keep missing counts unknown. Grade the answer against an independent key and confirm evidence in successful tool results. Report extra prose separately. Distinguish calls in a batch from round trips, and repeated evidence from a useful wider read. See `docs/MODEL_CONTEXT.md` in the ahi checkout.

## Decide and repeat

Reject a lost control pass or a safety regression. For equal pass sets, compare request totals on those passes against both controls. A saving must meet the declared margin and exceed the difference between controls in each block. Report passes over attempts and median time on correct runs per task and client. Apply a runner's declared decision rule when it owns the experiment.

Keep the candidate as the next baseline only after a replicated gain and a successful held-out check. If only scripted replies were available, restrict any conclusion to measured mechanics. Mark behavioral claims inconclusive. Otherwise retain the previous baseline. Record the reason and the next single change. Stop on budget exhaustion, unstable controls, a failed check or no worthwhile remaining proposal. Preserve incomplete ledgers separately. A recommendation does not authorize installation, publication or deployment.
