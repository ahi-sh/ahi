# list recipes
help:
    just --list

# format the code
fmt:
    cargo fmt --all

# alias for fmt
format: fmt

# check formatting without writing changes
fmt-check:
    cargo fmt --all -- --check

# lint the code without writing changes
lint:
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

# apply automatic clippy fixes
lint-fix:
    cargo clippy --workspace --all-targets --all-features --locked --fix -- -D warnings

# run tests
test:
    cargo test --workspace --all-features --locked

# run the architecture boundary checks only
check-arch:
    cargo test --locked --test architecture

# verify optional feature combinations and fail-closed schema behavior
check-features:
    cargo check --no-default-features --locked
    cargo check --no-default-features --features tools-signal --locked
    cargo check --no-default-features --features tools-hdl --locked
    cargo check --no-default-features --features ip --locked
    cargo check --no-default-features --features tools-ip --locked
    cargo test --no-default-features --locked --lib tools::tests::every_builtin_tool_has_explicit_schema_or_feature_fail_closed

# run mutation testing on the pure ahi-policy crate (requires cargo-mutants)
mutants *args:
    cargo mutants --package ahi-policy --exclude '**/kani_proofs.rs' {{args}} -- --locked

# run targeted mutation testing on policy and YAML safety boundaries
mutants-security *args:
    cargo mutants --package ahi-policy --exclude '**/kani_proofs.rs' {{args}} -- --locked
    cargo mutants --file src/precommit/policy.rs --file src/yaml_safe.rs {{args}} -- --locked

# verify markdown links across docs/ and .agents/skills/
check-links:
    python3 scripts/check-doc-links.py

# run offline Python helper tests
test-python:
    pytest -q

# compare a saved baseline executable with the development build on loopback
eval-offline baseline:
    cargo build --locked --bin ahi
    out="$(mktemp -d)" && echo "Offline results in $out/eval" && python3 scripts/eval-core-prompt.py --same-prompt --baseline {{quote(baseline)}} --candidate target/debug/ahi --out "$out/eval"

# run deterministic offline domain-tool workflow eval (signal, HDL, IP, Plan boundary)
eval-domain:
    cargo build --locked --bin ahi
    python3 scripts/eval-domain-tools.py --candidate target/debug/ahi

# run deterministic offline eval comparing skill-heavy vs. cli_tools workflows and boundaries
eval-cli-tools:
    cargo build --locked --bin ahi
    python3 scripts/eval-cli-tools.py --candidate target/debug/ahi

# check documentation with rustdoc warnings denied
doc-check:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked

# verify package contents without publishing (the member crates are packaged with ahi)
package:
    cargo package --workspace

# fail when a member crate's published version differs from the tree (needs network)
check-published:
    bash scripts/check-published-members.sh

# build the crate
build:
    cargo build --release --locked

# format, lint, feature-matrix, test, document, verify doc links, and package like CI
check: fmt-check lint check-features test doc-check check-links package check-published

# run the same checks and build mirrored by CI, plus supply-chain checks and the version smoke
ci: check build
    bash scripts/install-supply-chain-tools.sh
    cargo deny check
    cargo audit
    bash scripts/smoke-version.sh

# Cut a GitHub release for an explicit SemVer version.
# Do not run this recipe as part of ordinary development. It tags, pushes, and opens a GitHub release.
cut-release *args:
    ./scripts/cut-release.sh {{args}}

# run the crate
dev:
    cargo run

# run the development TUI
tui:
    cargo run -- tui

# run the development TUI with its own state
tui-dev:
    cargo run -- --state-dir "$HOME/.local/state/ahi-dev" tui
