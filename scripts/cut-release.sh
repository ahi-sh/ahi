#!/usr/bin/env bash
set -euo pipefail

# shellcheck source=scripts/python_runner.sh
source "$(dirname "${BASH_SOURCE[0]}")/python_runner.sh"

usage() {
  cat <<'USAGE'
Usage: scripts/cut-release.sh [--dry-run] --version <semver> [--notes-file <path>]
       scripts/cut-release.sh --print-current-version
       scripts/cut-release.sh --print-next-version

Cuts a release for the root Cargo package.

Options:
  --dry-run                 Run local validation and restore local version edits.
  --version <semver>        Required for real releases; next version is not inferred.
  --notes-file <path>       Use curated GitHub release notes from this file.
  --print-current-version   Print the root Cargo package version and exit.
  --print-next-version      Explain why next-version inference is unavailable.
  -h, --help                Show this help.
USAGE
}

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

package_name="ahi"
dry_run=0
version=""
notes_file=""
print_current=0
print_next=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      dry_run=1
      shift
      ;;
    --version)
      version="${2:-}"
      if [[ -z "$version" ]]; then
        echo "error: --version requires a value" >&2
        exit 2
      fi
      shift 2
      ;;
    --notes-file)
      notes_file="${2:-}"
      if [[ -z "$notes_file" ]]; then
        echo "error: --notes-file requires a path" >&2
        exit 2
      fi
      shift 2
      ;;
    --print-current-version)
      print_current=1
      shift
      ;;
    --print-next-version)
      print_next=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

current_version="$(
  run_python <<'PY'
import pathlib
import tomllib

manifest = pathlib.Path("Cargo.toml")
print(tomllib.loads(manifest.read_text())["package"]["version"])
PY
)"

if [[ "$print_current" -eq 1 ]]; then
  echo "$current_version"
  exit 0
fi

if [[ "$print_next" -eq 1 ]]; then
  echo "Next version cannot be inferred safely for ahi; pass --version <semver>." >&2
  exit 2
fi

if [[ -z "$version" ]]; then
  echo "error: --version <semver> is required because this repo has no documented next-version policy" >&2
  usage >&2
  exit 2
fi

if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]]; then
  echo "error: version must be SemVer, such as 0.1.1" >&2
  exit 2
fi

if [[ -n "$notes_file" && ! -f "$notes_file" ]]; then
  echo "error: notes file not found: $notes_file" >&2
  exit 2
fi

if [[ -n "$(git status --porcelain)" ]]; then
  echo "error: working tree must be clean before cutting a release" >&2
  exit 1
fi

tag="v$version"
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  echo "error: local tag already exists: $tag" >&2
  exit 1
fi
if git ls-remote --exit-code --tags origin "$tag" >/dev/null 2>&1; then
  echo "error: remote tag already exists: $tag" >&2
  exit 1
fi

branch="$(git branch --show-current)"
if [[ "$dry_run" -eq 0 && "$branch" != "main" ]]; then
  echo "error: real releases must run from main; current branch is $branch" >&2
  exit 1
fi

if [[ "$dry_run" -eq 0 ]]; then
  gh auth status >/dev/null
fi

tmp_dir=""
restore_dry_run() {
  if [[ -n "$tmp_dir" && -d "$tmp_dir" ]]; then
    cp "$tmp_dir/Cargo.toml" Cargo.toml
    cp "$tmp_dir/Cargo.lock" Cargo.lock
    rm -rf "$tmp_dir"
  fi
}

if [[ "$dry_run" -eq 1 ]]; then
  tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/cut-release.XXXXXX")"
  cp Cargo.toml "$tmp_dir/Cargo.toml"
  cp Cargo.lock "$tmp_dir/Cargo.lock"
  trap restore_dry_run EXIT
fi

if [[ "$version" != "$current_version" ]]; then
run_python "$version" <<'PY'
import pathlib
import re
import sys

version = sys.argv[1]
manifest = pathlib.Path("Cargo.toml")
text = manifest.read_text()
updated = re.sub(r'(?m)^version = "[^"]+"$', f'version = "{version}"', text, count=1)
if updated == text:
    raise SystemExit("failed to update package version in Cargo.toml")
manifest.write_text(updated)
PY

run_python "$package_name" "$version" <<'PY'
import pathlib
import re
import sys

package_name = sys.argv[1]
version = sys.argv[2]
lockfile = pathlib.Path("Cargo.lock")
blocks = re.split(r"(?=^\[\[package\]\]$)", lockfile.read_text(), flags=re.MULTILINE)
updated_blocks = []
changed = False
for block in blocks:
    if re.search(rf'(?m)^name = "{re.escape(package_name)}"$', block):
        new_block, count = re.subn(r'(?m)^version = "[^"]+"$', f'version = "{version}"', block, count=1)
        if count != 1:
            raise SystemExit(f"failed to update {package_name} version in Cargo.lock")
        updated_blocks.append(new_block)
        changed = True
    else:
        updated_blocks.append(block)
if not changed:
    raise SystemExit(f"package {package_name} not found in Cargo.lock")
lockfile.write_text("".join(updated_blocks))
PY
fi

# A version prepared in a PR must also be present in the lockfile.
cargo metadata --locked --no-deps --format-version 1 >/dev/null

bash scripts/check-published-members.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
# Package in a fresh target directory: reused package archives can contain
# older contents for an unchanged member version and fail verification even
# when the published-member check and workspace build both pass.
(
  package_target="$(mktemp -d "${TMPDIR:-/tmp}/ahi-release-package.XXXXXX")"
  trap 'rm -rf "$package_target"' EXIT
  CARGO_TARGET_DIR="$package_target" cargo package --workspace --allow-dirty
)

if [[ "$dry_run" -eq 1 ]]; then
  echo "Dry run succeeded for $package_name $tag."
  if [[ "$version" != "$current_version" ]]; then
    echo "Would commit Cargo.toml and Cargo.lock."
  fi
  echo "Would tag $tag, push main and $tag, then create the GitHub release."
  if [[ -n "$notes_file" ]]; then
    echo "Would run: gh release create $tag --verify-tag --notes-file $notes_file"
  else
    echo "Would run: gh release create $tag --verify-tag --generate-notes"
  fi
  exit 0
fi

if [[ "$version" != "$current_version" ]]; then
  git add Cargo.toml Cargo.lock
  git commit -m "chore: release $tag"
fi
git tag -a "$tag" -m "Release $tag"
git push origin HEAD
git push origin "$tag"

if [[ -n "$notes_file" ]]; then
  gh release create "$tag" --verify-tag --notes-file "$notes_file"
else
  gh release create "$tag" --verify-tag --generate-notes
fi
