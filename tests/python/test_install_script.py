"""Exercise the user-local installer against offline release fixtures."""

import hashlib
import io
import os
from pathlib import Path
import subprocess
import shutil
import tarfile
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[2] / "scripts" / "install.sh"
VERSION = "1.2.3"


class InstallScriptTests(unittest.TestCase):
    def run_installer(self, system, architecture, release_arch, failure=None):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "user home"
            home.mkdir()
            dest = home / ".local" / "bin"
            dest.mkdir(parents=True)
            installed = dest / "ahi"
            installed.write_text("previous binary\n")
            release = root / "release"
            release.mkdir()
            archive_name = f"ahi-{VERSION}-{release_arch}.tar.gz"
            archive = release / archive_name
            payload = f"#!/bin/sh\nprintf 'ahi {VERSION}\\n'\n".encode()
            with tarfile.open(archive, "w:gz") as tar:
                member = tarfile.TarInfo("ahi")
                member.size = len(payload)
                member.mode = 0o755
                tar.addfile(member, io.BytesIO(payload))
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            if failure == "checksum":
                digest = "0" * 64
            sums_suffix = "macos-sha256sums" if system == "Darwin" else "sha256sums"
            sums = release / f"ahi-{VERSION}-{sums_suffix}.txt"
            sums.write_text(f"{digest}  {archive_name}\n")
            commands = root / "commands"
            commands.mkdir()
            uname = commands / "uname"
            uname.write_text(f'#!/bin/sh\ncase "$1" in -s) echo {system};; -m) echo {architecture};; esac\n')
            uname.chmod(0o755)
            gh = commands / "gh"
            gh.write_text('''#!/bin/sh
set -eu
case "$1 $2" in
  "auth status") [ "${FAILURE:-}" != authentication ] ;;
  "release view") echo v1.2.3 ;;
  "release download")
    shift 3
    while [ "$#" -gt 0 ]; do
      if [ "$1" = --pattern ]; then cp "$FIXTURE/$2" .; fi
      shift 2
    done ;;
  "api repos/ahi-sh/ahi/commits/v1.2.3") printf '%040d\\n' 1 ;;
  "attestation verify")
    printf '%s\\n' "$*" >> "$VERIFY_LOG"
    [ "${FAILURE:-}" != attestation ] ;;
  *) exit 1 ;;
esac
''')
            gh.chmod(0o755)
            log = root / "verified"
            env = dict(os.environ, HOME=str(home), SHELL="/bin/zsh", ZDOTDIR=str(home),
                       PATH=f"{commands}:{os.environ['PATH']}", FIXTURE=str(release),
                       VERIFY_LOG=str(log), FAILURE=failure or "", GH_PROMPT_DISABLED="1")
            env.pop("AHI_INSTALL_DIR", None)
            env.pop("AHI_INSTALL_TAG", None)
            result = subprocess.run(["bash"], input=INSTALLER.read_text(), text=True,
                                    env=env, capture_output=True, check=False)
            self.assertEqual(not failure, result.returncode == 0, result.stderr)
            self.assertEqual([], list(dest.glob('.ahi-install.*')))
            if failure:
                self.assertEqual("previous binary\n", installed.read_text())
                self.assertFalse((home / ".zshrc").exists())
            else:
                self.assertEqual(payload, installed.read_bytes())
                for asset in (archive_name, sums.name):
                    expected = (
                        f"attestation verify {asset} --repo ahi-sh/ahi "
                        f"--source-ref refs/tags/v{VERSION} --source-digest {'0' * 39}1 "
                        "--signer-workflow ahi-sh/ahi/.github/workflows/release_binary_assets.yml "
                        "--predicate-type https://slsa.dev/provenance/v1"
                    )
                    self.assertIn(expected, log.read_text())
                subprocess.run(["bash", str(INSTALLER)], env=env, capture_output=True, check=True)
                self.assertEqual(1, (home / ".zshrc").read_text().count('export PATH="$HOME/.local/bin:$PATH"'))

    def test_portable_gh_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
            commands = root / "commands"
            commands.mkdir()
            for name in ("bash", "mkdir", "mktemp", "rm", "tar", "gzip", "chmod", "mv", "grep", "cp"):
                (commands / name).symlink_to(shutil.which(name))
            uname = commands / "uname"
            uname.write_text('#!/bin/sh\ncase "$1" in -s) echo Linux;; -m) echo x86_64;; esac\n')
            uname.chmod(0o755)
            artifact = root / "gh.tar.gz"
            payload = b'#!/bin/sh\ncase "$1" in --version) echo "gh version 2.108.0";; auth) exit 0;; *) exit 1;; esac\n'
            with tarfile.open(artifact, "w:gz") as tar:
                member = tarfile.TarInfo("gh_2.108.0_linux_amd64/bin/gh")
                member.size = len(payload)
                member.mode = 0o755
                tar.addfile(member, io.BytesIO(payload))
            curl = commands / "curl"
            curl.write_text('''#!/bin/sh
[ "$2" = https://github.com/cli/cli/releases/download/v2.108.0/gh_2.108.0_linux_amd64.tar.gz ] || exit 1
cp "$FIXTURE" "$4"
''')
            curl.chmod(0o755)
            # Model the pinned upstream archive digest without shipping a GitHub CLI binary in tests.
            checksum = commands / "sha256sum"
            checksum.write_text('''#!/bin/sh
if [ "${FAILURE:-}" = checksum ]; then printf '%064d  %s\n' 0 "$1"; else
  printf '09e70fd99387e52be0194131aafbac111d3404970ccc0a936f77654bba5f691e  %s\n' "$1"
fi
''')
            checksum.chmod(0o755)
            env = dict(os.environ, HOME=str(home), SHELL="/bin/zsh", ZDOTDIR=str(home),
                       PATH=str(commands), FIXTURE=str(artifact), GH_PROMPT_DISABLED="1")
            env.pop("AHI_INSTALL_DIR", None)
            env.pop("AHI_INSTALL_TAG", None)
            dest = home / ".local" / "bin"
            result = subprocess.run(["bash", str(INSTALLER), "--gh-only"], env=dict(env, FAILURE="checksum"),
                                    capture_output=True, text=True, check=False)
            self.assertNotEqual(0, result.returncode)
            self.assertIn("checksum mismatch", result.stderr)
            self.assertFalse((dest / "gh").exists())
            subprocess.run(["bash", str(INSTALLER), "--gh-only"], env=env, capture_output=True, check=True)
            self.assertEqual(payload, (dest / "gh").read_bytes())
            self.assertFalse((dest / "ahi").exists())
            self.assertIn('export PATH="$HOME/.local/bin:$PATH"', (home / ".zshrc").read_text())
            # Reuse the portable binary without a second download.
            curl.unlink()
            subprocess.run(["bash", str(INSTALLER), "--gh-only"], env=env, capture_output=True, check=True)

    def test_linux_x86_64(self):
        self.run_installer("Linux", "x86_64", "linux-x86_64")

    def test_linux_aarch64(self):
        self.run_installer("Linux", "aarch64", "linux-aarch64")

    def test_macos(self):
        self.run_installer("Darwin", "arm64", "macos-aarch64")

    def test_failed_verification_preserves_binary(self):
        for failure in ("attestation", "checksum", "authentication"):
            with self.subTest(failure=failure):
                self.run_installer("Linux", "x86_64", "linux-x86_64", failure)
