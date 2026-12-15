# Formal Verification Specifications

This directory holds executable specifications and instructions for the formal
verification layers guarding `ahi`'s authorization and concurrency invariants.

## 1. TLA+ model of one local session

[LocalTurn.tla](LocalTurn.tla) describes the [turn owner](../src/agent/runtime/mod.rs)
and [approval and cancellation handling](../src/agent/runtime/turn.rs).
Each run has a fixed input fingerprint. A writer admits one run at a time.
A matching replay reads the stored result. A stopped writer can leave a
pending run on disk. `Interrupted` models that read-only recovery state.

- `AtMostOnePendingTurn` checks that only the current run can lack settlement.
- `NoDuplicateEffects` and `NoDispatchAfterCancel` constrain dispatch by run
  and call ordinal. A command already dispatched can still have effects.
  The model assumes authorization and successful storage acknowledgements.
- `ExitStopsAdmission` prohibits new work during exit. Under weak fairness
  of clock ticks and timeout handling, approval and cancellation waits end.
  Writer loss leaves the request available for inspection.

The [seeded simulation](../tests/dst.rs) uses 500 schedules of 80 steps with
a virtual clock and approval channels. A schedule ends in either a graceful
exit or a writer handoff. Every twentieth schedule also exercises
the file store, checks duplicate admissions and attempt ordering, and compares
the reopened session with the expected settled and pending runs. The
[CLI checks](../tests/exec.rs) stop a real writer during a provider request.
They confirm that a competing writer is refused and that reopening never
resends the request. The [runtime tests](../src/agent/runtime/tests.rs) exercise
the live turn transitions.

Run the Rust checks from the repository root. The CLI checks need loopback access.

```sh
cargo test --locked --test dst --test exec
cargo test --locked --lib agent::runtime::tests
```

Run TLC separately if `tla2tools.jar` is available.

```sh
java -cp /path/to/tla2tools.jar tlc2.TLC \
  -config specs/LocalTurn.cfg \
  specs/LocalTurn.tla
```

## 2. Kani Bounded Model Checking (`ahi-policy`)

[crates/ahi-policy/src/kani_proofs.rs](../crates/ahi-policy/src/kani_proofs.rs)
contains `#[cfg(kani)]` harnesses proving exhaustive properties over
`AuthorizedCall`, `ExecutionMode`, `BuiltinTool`, and `path_within`:

- `prove_authorized_call_never_mints_from_deny`
- `prove_authorized_call_requires_explicit_approval_for_ask`
- `prove_plan_mode_never_allows_mutating_builtin_tools`
- `prove_host_paths_exclusive_to_full_access`
- `prove_path_within_component_boundary_soundness`

Run with [Kani](https://model-checking.github.io/kani/):

```sh
cargo kani --package ahi-policy
```

## 3. Mutation Testing (`cargo-mutants`)

Run targeted mutation testing on the pure policy and security-boundary crates
using the [justfile](../justfile) recipes:

```sh
just mutants           # crates/ahi-policy
just mutants-security  # crates/ahi-policy + src/precommit/policy.rs + src/yaml_safe.rs
```
