# Formal Verification Specifications

This directory holds executable specifications and instructions for the formal
verification layers guarding `ahi`'s authorization and concurrency invariants.

## 1. TLA+ Protocol Model (`ahi serve`)

[ServiceTurnProtocol.tla](ServiceTurnProtocol.tla) models the single-session
turn lifecycle in [src/service/mod.rs](../src/service/mod.rs) and mirrors the
seeded state-machine simulation in [tests/dst.rs](../tests/dst.rs):

- **Safety invariants:** `TypeOK`, `AtMostOneActiveTurn`, `NoDuplicateEffects`,
  `NoEffectAfterCancel`, `SubscriberDisjointness`, and
  `ShutdownCancelsActiveTurn`.
- **Liveness properties:** `AskEventuallyResolves`, `CancelEventuallyFinishes`,
  and `ShutdownEventuallyDrains` under weak fairness of clock ticks and
  timeout/drain transitions.

Run with TLC (TLA+ toolbox / `tla2tools.jar`):

```sh
java -cp /path/to/tla2tools.jar tlc2.TLC \
  -config specs/ServiceTurnProtocol.cfg \
  specs/ServiceTurnProtocol.tla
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
