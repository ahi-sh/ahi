# `ahi-policy`

Pure, zero-IO authorization policy model, evaluator, execution modes, session grants,
and `AuthorizedCall` capability tokens for [`ahi`](https://github.com/ahi-sh/ahi).

This crate intentionally forbids `unsafe` code and takes no filesystem, process,
network, or terminal UI dependencies so policy evaluation remains isolated and
independently testable.
