# Install tools for source analysis

Run `ahi tools setup` to print this guide from the installed binary. File operations, text search (`search_files`), and skill discovery and loading come with ahi. Choose the external tools for the operations you use.

Install analyzers on the host that executes the turn. Standalone chat uses the local process. Service-backed chat uses the environment of `ahi serve`. Put analyzer executables on that process's `PATH`, outside the repository being inspected. A policy rule must also grant the requested ahi tool. For a build over SSH, install the build toolchain on the selected remote target.

## Python

Install uv with `brew install uv` on macOS, `curl -LsSf https://astral.sh/uv/install.sh | sh` on Linux, or `winget install --id astral-sh.uv -e` in Windows PowerShell. Open a new shell and run `uv --version`. [Install uv](https://docs.astral.sh/uv/getting-started/installation/)

Python symbol lookup uses `ty server` and a Python 3 interpreter. If the host provides `python3` or `python`, keep that interpreter. To make uv supply a default interpreter, run `uv python install --default`. Verify that `python3 --version` or `python --version` reports Python 3 in the serving environment. [Install Python with uv](https://docs.astral.sh/uv/guides/install-python/)

```sh
uv tool install ty@latest
ty --version
ty server --help
```

Use `uv tool dir --bin` to locate the installed executable. If the shell cannot find it, run `uv tool update-shell` and open a new shell. For a service, include that directory in its launch environment. Update ty with `uv tool upgrade ty`. [ty installation](https://docs.astral.sh/ty/installation/)

Use `uv venv` to create a project environment and `uv run` to run scripts or tests. For a project that declares pytest, run `uv run python -m pytest`. To run the suite with a temporary pytest dependency, use `uv run --with pytest python -m pytest`. For linting and formatting, install Ruff with `uv tool install ruff@latest`. Check a checkout with `ruff check .` and `ruff format --check .`. Run `ruff format .` to apply formatting. [pytest documentation](https://docs.pytest.org/en/stable/getting-started.html) · [Ruff documentation](https://docs.astral.sh/ruff/)

For an editor that uses Jedi, run `uv tool install jedi-language-server@latest`. Verify with `jedi-language-server --version` and update with `uv tool upgrade jedi-language-server`. This supplies the Jedi library in the editor server's isolated environment. Ahi uses ty for `lookup_symbol`. [Jedi Language Server installation](https://pypi.org/project/jedi-language-server/)

## Structural search

Install ast-grep for `search_code` and structural replacement previews in Python, Rust, C, and C++. With uv, run `uv tool install ast-grep-cli@latest`. Homebrew also provides it with `brew install ast-grep`. Verify the executable with `ast-grep --version`. General HDL search also uses ast-grep. Named instance patterns have a built-in matcher. [ast-grep installation](https://ast-grep.github.io/guide/quick-start.html)

### Build the SystemVerilog grammar

The verified combination is ast-grep 0.51.1 and `tree-sitter-systemverilog` v0.5.0 (Tree-sitter ABI 15). The release includes the generated C parser for both Verilog and SystemVerilog. Building it requires Git and a C compiler. The generated parser can compile directly, without a separate Tree-sitter CLI. Match the library architecture to the ast-grep executable and install the library outside the launch and search repositories. [Upstream source and MIT license](https://github.com/gmlarumbe/tree-sitter-systemverilog/tree/306458a919c0409e0ee53d5bf8731eb69915d7d1) · [ast-grep custom languages](https://ast-grep.github.io/advanced/custom-language.html)

Choose the prerequisites for the host.

- **macOS** — Run `xcode-select --install` for Git, Clang, and Make. Confirm with `git --version`, `cc --version`, and `make --version`. [Apple command line tools](https://developer.apple.com/documentation/xcode/installing-the-command-line-tools/)
- **Debian or Ubuntu** — Run `sudo apt install git build-essential`. Confirm with `git --version`, `cc --version`, and `make --version`. [Git installation](https://git-scm.com/install/linux)
- **Windows x64** — Install MSYS2. In its UCRT64 shell, run `pacman -S --needed git make mingw-w64-ucrt-x86_64-gcc`. Confirm with `git --version`, `gcc --version`, and `make --version`. Run the Windows build commands below in that shell. [MSYS2 installation](https://www.msys2.org/)

From a build directory outside the inspected repositories, fetch the same parser on each platform.

```sh
git clone --depth 1 --branch v0.5.0 https://github.com/gmlarumbe/tree-sitter-systemverilog.git
git -C tree-sitter-systemverilog checkout --detach 306458a919c0409e0ee53d5bf8731eb69915d7d1
```

Build on macOS with Apple Clang.

```sh
mkdir -p "$HOME/.local/lib/ahi"
cc -O2 -fPIC -dynamiclib -Itree-sitter-systemverilog/src \
  tree-sitter-systemverilog/src/parser.c -o "$HOME/.local/lib/ahi/systemverilog.dylib"
export AHI_SYSTEMVERILOG_GRAMMAR="$HOME/.local/lib/ahi/systemverilog.dylib"
```

Build on Linux with the system C compiler.

```sh
mkdir -p "$HOME/.local/lib/ahi"
cc -O2 -fPIC -shared -Itree-sitter-systemverilog/src \
  tree-sitter-systemverilog/src/parser.c -o "$HOME/.local/lib/ahi/systemverilog.so"
export AHI_SYSTEMVERILOG_GRAMMAR="$HOME/.local/lib/ahi/systemverilog.so"
```

Build on Windows x64 in the UCRT64 shell.

```sh
grammar_dir="$(cygpath -u "$LOCALAPPDATA")/ahi/grammars"
mkdir -p "$grammar_dir"
gcc -O2 -shared -Itree-sitter-systemverilog/src \
  tree-sitter-systemverilog/src/parser.c -o "$grammar_dir/systemverilog.dll"
export AHI_SYSTEMVERILOG_GRAMMAR="$(cygpath -aw "$grammar_dir/systemverilog.dll")"
```

Set `AHI_SYSTEMVERILOG_GRAMMAR` to the absolute library path in the environment of `ahi serve` for service-backed turns. Verify with `search_code` in a workspace containing an `.sv` module with a continuous assignment. Use the arguments below and check the returned source location.

```json
{"language":"systemverilog","pattern":"module m; assign $DST = $SRC; endmodule","selector":"continuous_assign","inside":"module_declaration"}
```
If the grammar cannot load, check the library architecture, the exported `tree_sitter_systemverilog` symbol, and the serving process's ast-grep version.

Start ahi from the shell where you exported the library path, or set the same absolute path in its launch environment. On Windows, pass the native path printed by `cygpath -aw` when starting ahi from PowerShell or a service.

The released Linux ARM64 binary in v0.36.0 reports `cannot open the working directory for tools` before it starts ast-grep. That binary uses incorrect directory-open flags on ARM64. Use a build containing the ARM64 fix for that host. The v0.36.0 Linux x86-64 and Windows x64 binaries support the query above.

## Language-specific lookup

- **Rust** — Install rustup from the platform installer. On Linux or macOS, run `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`. On Windows, run the official `rustup-init.exe`. Open a new shell, run `rustup component add rust-analyzer`, and check `rustc --version` and `cargo --version`. Run `rust-analyzer lsif --help` and confirm it lists `--num-threads`. If the component lacks that interface, install a matching rust-analyzer CLI from its release archive outside the workspace. Put that executable ahead of the rustup proxy on the serving process's `PATH`, then repeat the LSIF check. [Rust installation](https://rust-lang.org/tools/install/) · [rust-analyzer installation](https://rust-analyzer.github.io/book/installation.html) · [rust-analyzer binaries](https://github.com/rust-lang/rust-analyzer/releases)
- **C and C++** — Install Clang with `sudo apt install clang` on Debian or Ubuntu, `xcode-select --install` on macOS, or `pacman -S mingw-w64-ucrt-x86_64-clang` in Windows MSYS2 UCRT64. Verify `clang --version` and `clang++ --version` and supply the compilation database for the translation unit. [Clang installation](https://clang.llvm.org/get_started.html)
- **Verilog and SystemVerilog** — Install a Verilator build with JSON tree and metadata output on the host where the HDL build runs. Check `verilator --help` for `--json-only`, `--json-only-output`, and `--json-only-meta-output`. If the packaged binary lacks a flag, select a newer release with all three. Generate the two artifacts for the selected build and make them available to ahi for symbol lookup. [Verilator installation](https://verilator.org/guide/latest/install.html)

## Build and test diagnostics

Install the commands used by the project on the local or SSH build host. The Rust toolchain supplies Cargo for `cargo check` and `cargo test`. The compiler packages above supply Make for Makefile projects. For projects using CMake or CTest, use `brew install cmake`, `sudo apt install cmake`, or `winget install --id Kitware.CMake -e`. Confirm with `cmake --version` and `ctest --version`. The Python section covers pytest. [CMake installation](https://cmake.org/download/)

For HDL, install only the packages the build calls. Icarus Verilog supplies `iverilog` to compile and `vvp` to simulate. Yosys supplies `yosys` for synthesis. Verilator supplies `verilator` for lint, compilation, and JSON output.

- **macOS** — With Homebrew, run `brew install icarus-verilog yosys verilator`. [Homebrew installation](https://brew.sh/)
- **Debian or Ubuntu** — Run `sudo apt install iverilog yosys verilator`.
- **Windows x64** — Download the Windows OSS CAD Suite, extract it, and open its `start.bat` shell before starting ahi or the build. The suite also publishes macOS and Linux packages. [OSS CAD Suite installation and included tools](https://github.com/YosysHQ/oss-cad-suite-build#installation)

Check the executables with `iverilog -V`, `vvp -V`, `yosys -V`, and `verilator --version`. For HDL lookup, also check the Verilator JSON options above. [Icarus Verilog installation](https://steveicarus.github.io/iverilog/getting_started/installation.html) · [Yosys installation](https://yosys.readthedocs.io/projects/yosys/en/latest/getting_started/installation.html)

## SSH build targets

The machine running the turn needs the OpenSSH client. macOS includes `ssh`. On Debian or Ubuntu, run `sudo apt install openssh-client`. On Windows, run `Add-WindowsCapability -Online -Name OpenSSH.Client~~~~0.0.1.0` in an administrator PowerShell. Verify `ssh -V` under the account that runs ahi. [OpenSSH for Windows](https://learn.microsoft.com/en-us/windows-server/administration/openssh/openssh_install_firstuse)

The target needs a running SSH server, a POSIX-compatible login shell, and an executable `/usr/bin/python3`. On Debian or Ubuntu, install `sudo apt install openssh-server python3` and enable the server on the intended target with `sudo systemctl enable --now ssh`. On macOS enable Remote Login and check `/usr/bin/python3 --version` on the target. Install the target's own compiler, simulator, or test runner in the noninteractive login environment. [Ubuntu OpenSSH server](https://documentation.ubuntu.com/server/how-to/security/openssh-server/) · [macOS Remote Login](https://support.apple.com/guide/mac-help/allow-a-remote-computer-to-access-your-mac-mchlp1066/mac)

Configure a key and verify the target's host key before testing. Replace `build-host` with the OpenSSH alias or login for the target. Run `ssh -o BatchMode=yes -o StrictHostKeyChecking=yes build-host /usr/bin/python3 --version` from the serving account. Register the login and checkout in `ssh-targets.json`, grant the target through the mode policy, and select it per tool call. [SSH target configuration and diagnostic examples](https://github.com/ahi-sh/ahi/blob/main/docs/BUILD_CONTEXT.md)

## Other ahi integrations

- **Updates** — Install GitHub CLI for `ahi update`. Use `brew install gh` on macOS or `winget install --id GitHub.cli -e` on Windows. Follow the GitHub CLI package instructions for Linux. Verify with `gh --version`. [GitHub CLI installation](https://cli.github.com/)
- **Development containers** — Install Podman or Docker for `ahi dev`. Follow the installer for the host platform and start the container engine. Verify the connection with `podman info` or `docker info`. [Podman installation](https://podman.io/docs/installation) · [Docker installation](https://docs.docker.com/get-docker/)
- **Terminal hosts** — Install Rex or Herdr Core for the corresponding terminal-host integration. Use the platform installation instructions and check that `rex --help` or `hc --help` runs in the operator environment. [Rex installation](https://www.superlogical.com/rex/docs/installation) · [Herdr Core installation](https://herdr.dev/core/)

For tool-call examples and build evidence, see [source search](https://github.com/ahi-sh/ahi/blob/main/docs/SOURCE_SEARCH.md) and [build context](https://github.com/ahi-sh/ahi/blob/main/docs/BUILD_CONTEXT.md).
