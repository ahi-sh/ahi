#!/usr/bin/env bash
# Run the maintained PTY smoke check with uv and the repository's pinned
# Python (.python-version) when uv is installed, falling back to python3
# (3.11+ syntax required, e.g. `Path | None` annotations) otherwise.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)

if command -v uv >/dev/null 2>&1; then
  cd "$root" && exec uv run --no-project scripts/smoke-model-picker.py "$@"
else
  cd "$root" && exec python3 scripts/smoke-model-picker.py "$@"
fi
