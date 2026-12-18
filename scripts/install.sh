#!/usr/bin/env bash
set -euo pipefail

install_ahi() {
  local repo=ahi-sh/ahi platform architecture checksum tag version archive sums dest commit actual profile shell_name file
  case "$(uname -s):$(uname -m)" in
    Darwin:arm64) platform=macos; architecture=aarch64; checksum=shasum ;;
    Linux:x86_64) platform=linux; architecture=x86_64; checksum=sha256sum ;;
    Linux:aarch64|Linux:arm64) platform=linux; architecture=aarch64; checksum=sha256sum ;;
    *) echo 'No prebuilt archive for this platform. Use cargo install ahi --locked.' >&2; return 1 ;;
  esac
  case ${1:-} in
    -h|--help) echo 'Usage: bash install.sh [vMAJOR.MINOR.PATCH]'; return 0 ;;
  esac
  if [[ $# -gt 1 ]]; then echo 'Expected at most one release tag.' >&2; return 2; fi
  if ! command -v gh >/dev/null; then
    echo 'GitHub CLI (gh) is required to verify release provenance. Install it in a user-writable directory from https://github.com/cli/cli/releases and run gh auth login.' >&2
    return 1
  fi
  tag=${1:-${AHI_INSTALL_TAG:-}}
  if [[ -z $tag ]]; then tag=$(gh release view --repo "$repo" --json tagName --jq .tagName); fi
  if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then echo 'Expected a stable vMAJOR.MINOR.PATCH tag.' >&2; return 2; fi
  version=${tag#v}
  archive="ahi-$version-$platform-$architecture.tar.gz"
  sums="ahi-$version-sha256sums.txt"
  if [[ $platform == macos ]]; then sums="ahi-$version-macos-sha256sums.txt"; fi
  dest=${AHI_INSTALL_DIR:-$HOME/.local/bin}
  mkdir -p "$dest"
  dest=$(cd "$dest" && pwd -P)
  if [[ -e $dest/ahi && ! -f $dest/ahi || -L $dest/ahi ]]; then
    echo "Refusing to replace non-regular file: $dest/ahi" >&2
    return 1
  fi
  work=$(mktemp -d "$dest/.ahi-install.XXXXXXXX")
  trap 'rm -rf "$work"' EXIT
  cd "$work"
  gh release download "$tag" --repo "$repo" --pattern "$archive" --pattern "$sums"
  commit=$(gh api "repos/$repo/commits/$tag" --jq .sha)
  if [[ ! $commit =~ ^[0-9a-f]{40}$ ]]; then echo 'Cannot resolve release commit.' >&2; return 1; fi
  for file in "$sums" "$archive"; do
    gh attestation verify "$file" --repo "$repo" --source-ref "refs/tags/$tag" --source-digest "$commit" \
      --signer-workflow "$repo/.github/workflows/release_binary_assets.yml" --predicate-type https://slsa.dev/provenance/v1
  done
  if [[ $checksum == shasum ]]; then actual=$(shasum -a 256 "$archive"); else actual=$(sha256sum "$archive"); fi
  if [[ $(awk -v name="$archive" '$2 == name { print }' "$sums") != "$actual" ]]; then
    echo 'Archive checksum or manifest contents differ.' >&2
    return 1
  fi
  if [[ $(tar -tzf "$archive") != ahi ]]; then echo 'Expected one archive member: ahi.' >&2; return 1; fi
  tar -xOzf "$archive" ahi > candidate
  chmod 755 candidate
  if [[ $(./candidate --version) != "ahi $version" ]]; then echo 'Binary version mismatch.' >&2; return 1; fi
  mv -f candidate "$dest/ahi"
  printf 'Installed ahi %s at %s/ahi. Use ahi update for subsequent releases.\n' "$version" "$dest"
  case ":$PATH:" in
    *":$dest:"*) return 0 ;;
  esac
  # The default destination has a portable shell expression. Custom destinations
  # can contain shell metacharacters, so leave PATH setup to the caller.
  if [[ -z ${AHI_INSTALL_DIR:-} ]]; then
    shell_name=${SHELL:-}
    shell_name=${shell_name##*/}
    case $shell_name in
      zsh) profile=${ZDOTDIR:-$HOME}/.zshrc ;;
      bash)
        profile=$HOME/.bashrc
        if [[ $platform == macos ]]; then
          profile=$HOME/.bash_profile
          if [[ ! -e $profile && -e $HOME/.bash_login ]]; then profile=$HOME/.bash_login; fi
          if [[ ! -e $profile && -e $HOME/.profile ]]; then profile=$HOME/.profile; fi
        fi
        ;;
      *) profile= ;;
    esac
    if [[ -n $profile ]]; then
      # shellcheck disable=SC2016
      local path_line='export PATH="$HOME/.local/bin:$PATH"'
      if [[ ! -f $profile ]] || ! grep -Fqx "$path_line" "$profile"; then
        if printf '\n%s\n' "$path_line" >> "$profile"; then
          printf 'Added ~/.local/bin to PATH in %s.\n' "$profile"
          printf 'Open a new terminal or run: %s\n' "$path_line"
          return 0
        fi
      else
        printf 'Open a new terminal or run: %s\n' "$path_line"
        return 0
      fi
    fi
  fi
  printf 'Add %s to your PATH, then open a new terminal.\n' "$dest"
}

# Keep the temporary directory cleanup in this subshell, including when piped to bash.
(install_ahi "$@")
