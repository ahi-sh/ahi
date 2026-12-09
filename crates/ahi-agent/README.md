# `ahi-agent`

UI-independent, HTTP-independent runtime contracts, conversation message types,
provider protocol descriptors, approval exchange primitives, and deterministic
runtime ports for [`ahi`](https://github.com/ahi-sh/ahi).

Depending only on `ahi-policy`, `ahi-durable`, `serde`, and `serde_json`, this
crate enforces Dependency Rules 1, 2, 4, and 5 at compile time and enables fast,
hermetic deterministic simulation testing of turn state machines.
