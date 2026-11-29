# Install tools for source analysis

Run `ahi tools setup` to print this guide from the installed binary. Choose the tools for the languages and operations you use. Ordinary text search (`search_files`) runs inside ahi.

Install analyzers on the host that executes the turn. Standalone chat uses the local process. Service-backed chat uses the environment of `ahi serve`. Put the executables on that process's `PATH`, outside the repository being inspected. A policy rule must also grant the requested ahi tool.

## Python

Python symbol lookup uses `ty server` and a Python 3 interpreter. Use uv to manage the interpreter and install the analyzer in its own environment. If the host already provides `python3` or `python`, keep that interpreter. To make uv supply the default interpreter on a fresh host, run `uv python install --default`. [Install uv](https://docs.astral.sh/uv/getting-started/installation/) · [Install Python with uv](https://docs.astral.sh/uv/guides/install-python/)

```sh
uv tool install ty@latest
ty --version
ty server --help
```

Use `uv tool dir --bin` to locate the installed executable. If the shell cannot find it, run `uv tool update-shell` and open a new shell. For a service, set its launch environment to include that directory. Update ty with `uv tool upgrade ty`. [ty installation](https://docs.astral.sh/ty/installation/)

Use `uv venv` to create a project environment and `uv run` to run scripts or tests. For linting and formatting, install Ruff with `uv tool install ruff@latest`. Check a checkout with `ruff check .` and `ruff format --check .`. Run `ruff format .` to apply formatting. [Ruff documentation](https://docs.astral.sh/ruff/)

For an editor that uses Jedi, run `uv tool install jedi-language-server@latest`. Verify with `jedi-language-server --version` and update with `uv tool upgrade jedi-language-server`. This supplies the Jedi library in the editor server's isolated environment. Ahi uses ty for `lookup_symbol`. [Jedi Language Server installation](https://pypi.org/project/jedi-language-server/)

## Structural search

Install ast-grep for `search_code` and structural replacement previews in Python, Rust, C, and C++. With uv, run `uv tool install ast-grep-cli@latest`. Homebrew also provides it with `brew install ast-grep`. Verify the executable with `ast-grep --version`. General HDL search also uses ast-grep. Named instance patterns have a built-in matcher. [ast-grep installation](https://ast-grep.github.io/guide/quick-start.html)

### Build the SystemVerilog grammar

The verified combination is ast-grep 0.51.1 and `tree-sitter-systemverilog` v0.5.0 (Tree-sitter ABI 15). This grammar provides Verilog and SystemVerilog node kinds. Its release includes the generated C parser. Build a native library for the host that serves ahi and place it outside the launch and search repositories. The following commands build the tested macOS library from the pinned upstream revision. [Upstream source and MIT license](https://github.com/gmlarumbe/tree-sitter-systemverilog/tree/306458a919c0409e0ee53d5bf8731eb69915d7d1) · [ast-grep custom languages](https://ast-grep.github.io/advanced/custom-language.html)

```sh
git clone https://github.com/gmlarumbe/tree-sitter-systemverilog.git
git -C tree-sitter-systemverilog checkout --detach 306458a919c0409e0ee53d5bf8731eb69915d7d1
mkdir -p "$HOME/.local/lib/ahi"
cc -O2 -fPIC -dynamiclib -Itree-sitter-systemverilog/src \
  tree-sitter-systemverilog/src/parser.c -o "$HOME/.local/lib/ahi/systemverilog.dylib"
export AHI_SYSTEMVERILOG_GRAMMAR="$HOME/.local/lib/ahi/systemverilog.dylib"
```

For Linux, use `-shared` and a `.so` output. For Windows, supply a compatible DLL. The library must export `tree_sitter_systemverilog`. Set `AHI_SYSTEMVERILOG_GRAMMAR` to its absolute path in the environment of `ahi serve` for service-backed turns. If a query reports that the grammar cannot load, check the library architecture, export, and the serving process's ast-grep version. The operator chooses the library. Model arguments can specify a syntax node name, such as `module_declaration`.

## Language-specific lookup

- **Rust.** Install Rust with rustup and add the analyzer with `rustup component add rust-analyzer`. Verify both `rustc --version` and `rust-analyzer lsif --help`. Ahi reads LSIF indexes. If the analyzer lacks that subcommand, select an LSIF-capable rust-analyzer on the serving process's `PATH`. [rust-analyzer installation](https://rust-analyzer.github.io/book/installation.html)
- **C and C++.** Install Clang, for example with `apt install clang` on Debian or Ubuntu, or `xcode-select --install` on macOS with the Apple toolchain. Verify with `clang --version`. Supply the compilation database for the translation unit you want to inspect. [Clang installation](https://clang.llvm.org/get_started.html)
- **Verilog and SystemVerilog.** Install Verilator on the build host, for example with `brew install verilator`. Check `verilator --help` for `--json-only`, `--json-only-output`, and `--json-only-meta-output`. Generate the tree and metadata for the selected build. Ahi reads those files for HDL symbol lookup. [Verilator installation](https://verilator.org/guide/latest/install.html)

For tool-call examples and build evidence, see [source search](https://github.com/ahi-sh/ahi/blob/main/docs/SOURCE_SEARCH.md) and [build context](https://github.com/ahi-sh/ahi/blob/main/docs/BUILD_CONTEXT.md).
