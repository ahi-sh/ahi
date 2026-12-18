#!/usr/bin/env bash
set -euo pipefail

install_portable_gh() {
  local platform=$1 architecture=$2 dest=$3 checksum=$4
  local gh_version=2.108.0 gh_asset gh_digest gh_archive gh_hash
  case "$platform:$architecture" in
    macos:aarch64)
      gh_asset="gh_${gh_version}_macOS_arm64.zip"
      gh_digest=1d64e18a3b08c9c22109179b4c7e71efee59851afdcf36a67f0dbedbb77dc509 ;;
    linux:x86_64)
      gh_asset="gh_${gh_version}_linux_amd64.tar.gz"
      gh_digest=09e70fd99387e52be0194131aafbac111d3404970ccc0a936f77654bba5f691e ;;
    linux:aarch64)
      gh_asset="gh_${gh_version}_linux_arm64.tar.gz"
      gh_digest=46bb1b078dc84ce817b6a14dc1eeb3e1d7c7e6c16f61a84b73ed8a2f4466df02 ;;
  esac
  if [[ -e $dest/gh || -L $dest/gh ]]; then
    echo "Refusing to replace existing GitHub CLI: $dest/gh" >&2
    return 1
  fi
  printf 'Downloading portable GitHub CLI %s for %s.\n' "$gh_version" "$platform"
  gh_archive="$work/$gh_asset"
  curl -fsSL "https://github.com/cli/cli/releases/download/v$gh_version/$gh_asset" -o "$gh_archive"
  if [[ $checksum == shasum ]]; then gh_hash=$(shasum -a 256 "$gh_archive"); else gh_hash=$(sha256sum "$gh_archive"); fi
  if [[ ${gh_hash%% *} != "$gh_digest" ]]; then echo 'Portable GitHub CLI archive checksum mismatch.' >&2; return 1; fi
  if [[ $platform == macos ]]; then
    unzip -p "$gh_archive" "${gh_asset%.zip}/bin/gh" > "$work/gh"
  else
    tar -xOzf "$gh_archive" "${gh_asset%.tar.gz}/bin/gh" > "$work/gh"
  fi
  chmod 755 "$work/gh"
  "$work/gh" --version
  mv "$work/gh" "$dest/gh"
  printf 'Installed GitHub CLI at %s/gh.\n' "$dest"
}

authenticate_gh() {
  local gh_cmd=$1
  if "$gh_cmd" auth status --hostname github.com >/dev/null 2>&1; then return 0; fi
  if ( : </dev/tty ) 2>/dev/null && [[ ${GH_PROMPT_DISABLED:-} != 1 ]]; then
    printf 'Sign in to GitHub to verify Ahi release provenance.\n'
    if "$gh_cmd" auth login --hostname github.com --web </dev/tty; then return 0; fi
  fi
  printf 'Run %q auth login --hostname github.com, then rerun the installer.\n' "$gh_cmd" >&2
  return 1
}

configure_install_path() {
  local dest=$1 platform=$2 profile shell_name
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

install_ahi() {
  local repo=ahi-sh/ahi platform architecture checksum tag version archive sums dest commit actual file gh_cmd gh_only=false
  case "$(uname -s):$(uname -m)" in
    Darwin:arm64) platform=macos; architecture=aarch64; checksum=shasum ;;
    Linux:x86_64) platform=linux; architecture=x86_64; checksum=sha256sum ;;
    Linux:aarch64|Linux:arm64) platform=linux; architecture=aarch64; checksum=sha256sum ;;
    *) echo 'No prebuilt archive for this platform. Use cargo install ahi --locked.' >&2; return 1 ;;
  esac
  case ${1:-} in
    -h|--help) echo 'Usage: bash install.sh [vMAJOR.MINOR.PATCH | --gh-only]'; return 0 ;;
    --gh-only) gh_only=true ;;
  esac
  if [[ $# -gt 1 ]]; then echo 'Expected one release tag or --gh-only.' >&2; return 2; fi
  if [[ $gh_only == false ]]; then
    tag=${1:-${AHI_INSTALL_TAG:-}}
    if [[ -n $tag && ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then echo 'Expected a stable vMAJOR.MINOR.PATCH tag.' >&2; return 2; fi
  fi
  dest=${AHI_INSTALL_DIR:-$HOME/.local/bin}
  mkdir -p "$dest"
  dest=$(cd "$dest" && pwd -P)
  if [[ $gh_only == false && ( -e $dest/ahi && ! -f $dest/ahi || -L $dest/ahi ) ]]; then
    echo "Refusing to replace non-regular file: $dest/ahi" >&2
    return 1
  fi
  work=$(mktemp -d "$dest/.ahi-install.XXXXXXXX")
  trap 'rm -rf "$work"' EXIT
  if command -v gh >/dev/null; then
    gh_cmd=gh
  else
    gh_cmd=$dest/gh
    if [[ ! -f $gh_cmd || ! -x $gh_cmd ]]; then
      install_portable_gh "$platform" "$architecture" "$dest" "$checksum"
    fi
  fi
  authenticate_gh "$gh_cmd"
  if [[ $gh_only == true ]]; then
    printf 'GitHub CLI is ready.\n'
    if [[ $gh_cmd != gh ]]; then configure_install_path "$dest" "$platform"; fi
    return 0
  fi
  if [[ -z $tag ]]; then tag=$("$gh_cmd" release view --repo "$repo" --json tagName --jq .tagName); fi
  if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then echo 'Expected a stable vMAJOR.MINOR.PATCH tag.' >&2; return 2; fi
  version=${tag#v}
  archive="ahi-$version-$platform-$architecture.tar.gz"
  sums="ahi-$version-sha256sums.txt"
  if [[ $platform == macos ]]; then sums="ahi-$version-macos-sha256sums.txt"; fi
  cd "$work"
  "$gh_cmd" release download "$tag" --repo "$repo" --pattern "$archive" --pattern "$sums"
  commit=$("$gh_cmd" api "repos/$repo/commits/$tag" --jq .sha)
  if [[ ! $commit =~ ^[0-9a-f]{40}$ ]]; then echo 'Cannot resolve release commit.' >&2; return 1; fi
  for file in "$sums" "$archive"; do
    "$gh_cmd" attestation verify "$file" --repo "$repo" --source-ref "refs/tags/$tag" --source-digest "$commit" \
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
  configure_install_path "$dest" "$platform"
}

# Keep the temporary directory cleanup in this subshell, including when piped to bash.
(install_ahi "$@")
