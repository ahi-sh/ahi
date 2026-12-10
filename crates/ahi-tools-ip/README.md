# `ahi-tools-ip`

Bounded, read-only LLM harness-tool wrapper over [`ahi-ip`](../ahi-ip) for [`ahi`](https://github.com/ahi-sh/ahi).

Exposes `ip_graph`, `ip_check`, and `ip_emit_preview` as pure read-only queries with deterministic 64 KiB output caps, leaving mutating operations (`ahi ip init`, `ahi ip lock`, `ahi ip emit -o`) strictly to the operator CLI.
