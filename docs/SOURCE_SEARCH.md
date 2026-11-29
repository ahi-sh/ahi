# Search source code

Use `search_files` to find text, including comments and strings. Use `search_code` to match syntax across formatting changes. Use `lookup_symbol` when two declarations have the same spelling or a caller uses an alias. Each operation runs on the host serving the turn.

For example, use the following tool arguments to find calls in a Python script. A multiline call matches. A comment containing the same text is only a text-search hit.

```json
{"path":"scripts","language":"python","pattern":"emit($X)","glob":"*.py","limit":20}
```

Structural results are JSON lines ordered by file and source offset. Each contains the matched source, its path, and start and exclusive end positions. Line numbers and UTF-16 columns start at one. To look up the declaration, pass the identifier's position, the enclosing project directory as `path`, and the source filename relative to that directory. Rust lookup accepts a `features` list. Omit it to use the crate defaults or pass an empty list to disable defaults.

## Outline a file and trace its entry point

Use `inspect_source` when the question concerns a declaration or the entry point selected by a build. The active file-tool policy must grant the inspection directory. Plan mode can inspect source. Source navigation reads project text or an existing compiler index. It does not launch the inspected application, import its modules, or start a simulation.

```json
{"operation":"outline","language":"python","path":"tools","source":"measure.py"}
```

Read `declarations` in source order. Each row gives a name, declaration kind, enclosing scope and inclusive one-based line range. Pass the returned workspace-relative path to `read_file`. Use `start_line` as its offset and `end_line - start_line + 1` as its limit. If an outline returns `next_offset`, request the same outline with that declaration offset.

For an entry trace, select the invocation or artifact that the developer actually uses. Read the returned steps in order. An unresolved step records where additional configuration, runtime input or a build artifact is necessary.

| Language | Example entry request | Evidence |
| --- | --- | --- |
| Python | `{"operation":"entry","language":"python","config":"pyproject.toml","select":"measure"}` | The console script declaration and its callable. Use `argv:["python","measure.py"]` for a standalone script or `argv:["python","-m","device"]` for a module launch. Input-dependent dispatch includes its source expression. |
| Rust | `{"operation":"entry","language":"rust","argv":["cargo","run","--bin","controller"]}` | The selected Cargo package manifest, crate root, unconditional main function and a statically resolvable module call. Feature-dependent or ambiguous source requires further evidence. |
| C or C++ | `{"operation":"entry","language":"cpp","config":"compile_commands.json","select":"control"}` | A compile-and-link entry for the executable. For separate compilation, pass the final link invocation in `argv`. An embedded entry flag can select a symbol other than `main`. The Clang inspection needs headers inside the granted source scope. |
| Verilog or SystemVerilog | `{"operation":"entry","language":"systemverilog","config":"control.tree.json","select":"Top","symbol":"Top.left"}` | A Verilator JSON index and its sibling metadata file identify the elaborated top, each named instance and its module definition. Two instances can have different paths to the same definition. |

Use the build context tool to establish compiler selections, target parameters and the revision associated with captured evidence. [Build context and diagnostics](BUILD_CONTEXT.md)

## Preview a replacement

`preview_replacement` accepts `kind` values `literal`, `regex`, and `structural`. A literal replacement copies each character. A regex replacement supports captures such as `$1`. Structural replacements reuse the metavariables bound by the search. The result is a unified diff. Use the existing edit tools and their write permissions to change a file.

```json
{"path":"scripts","kind":"structural","language":"python","pattern":"emit($X)","replacement":"record($X)"}
```

Search and preview use the harness file walk, including the selected directory's ignore rules, path checks, and sorted filenames. They skip binary, non-UTF-8, and oversized files. Each call reads up to 256 MiB with a 2 MiB limit per file. The default result limit is 100 and the maximum is 500. Output is bounded to 64 KiB. A truncation notice means more results or changes may exist. Narrow the directory or glob to inspect them.

For Python, Rust, C, and C++, structural queries use operator-provided `ast-grep` on the execution host. ahi sends copies of the selected source files to a private temporary directory. The parser receives a fixed configuration and discards its temporary files when the request ends. Pattern grammar matters. For example, the C statement pattern `emit($X);` includes its semicolon. See the [ast-grep rewrite reference](https://ast-grep.github.io/guide/rewrite-code.html).

For installation commands and checks on the serving host, run `ahi tools setup`. [Source analysis tool setup](ANALYSIS_TOOLS.md)

## Semantic providers

Each lookup operates inside the authorized directory. The analyzer reports unavailable input or unsupported configuration to the caller.

| Language | Provider and scope |
| --- | --- |
| Python | ahi starts `ty server` on a private copy of the permitted `.py` and `.pyi` files. The operator supplies `ty` and Python 3 on the serving process’s `PATH`. The Python adapter uses only the standard library. |
| Rust | An operator `rust-analyzer` with LSIF support and `rustc`. The selected crate’s edition, entry points, Cargo features, and native or explicit `target` determine the synthetic project. Build scripts and procedural macros do not run. External crate source and configuration produced by build scripts may be unavailable. |
| C and C++ | Clang analyzes one selected translation unit. Set `config` to a compilation database, `source` to the translation unit, and `select` to its output if several entries match. The compiler reads a private view of authorized project source and headers. Unsupported compiler options or missing SDK headers can make analysis unavailable. |
| Verilog and SystemVerilog | Use the selected build’s Verilator JSON tree. Pass its `.tree.json` as `config` and keep the corresponding `.tree.meta.json` beside it. Named port references use the compiler’s port identity. The source files and index must belong to the same checkout and build. |

For example, a separately authorized build can produce the HDL evidence with `verilator --json-only --top-module Top -f target.f --json-only-output target.tree.json --json-only-meta-output target.tree.meta.json`. A lookup on a named port then reads the selected index. Regenerate both files after changing inputs, defines, or file lists.

For HDL structural search, the built-in source matcher supports instance patterns with one named port constraint, such as `Child $INSTANCE(.clk($SIGNAL));`. It can match that port among several connections. An HDL replacement previews a complete matching instance. It skips instances with extra connections, parameters, or array dimensions to preserve details the template does not describe. General HDL ast-grep patterns require a grammar beyond the built-in matcher.

### Follow a Python import across files

Choose a `path` that contains both the caller and its imported modules. For example, suppose `src/consumer.py` imports `scale` from `calibrator` as `adjust`, then calls `adjust(5)` at the start of line 2. This request returns the range of the original `scale` definition in `src/calibrator.py`.

```json
{"language":"python","operation":"definition","path":"src","file":"consumer.py","line":2,"column":1}
```

To find uses, change `operation` to `references`. ahi starts from the definition and follows renamed imports through re-exports. The results can include an imported name as well as calls through its local alias. An unrelated function with the same name has its own references. A declaration with no uses returns `[no references in indexed source]`.

For an isolated setup, place an existing uv-managed Python environment and the operator's `ty` executable on the serving process’s `PATH` outside the workspace. Check `ty --version` on that host. If an import cannot be resolved, check that the requested directory includes every module in the import chain and that ignore rules permit those files. Dynamic imports and external packages can fall outside this source snapshot. Python structural patterns such as `adjust($X)` still use `ast-grep`. [ty code navigation](https://docs.astral.sh/ty/features/language-server/#code-navigation)

## Text search backend

The existing Rust search engine remains the backend for `search_files`. The table gives median warm latency in milliseconds for tracked source archives. The literal query was `fn main`. The regex was `pub\s+fn\s+\w+` in `*.rs`.

| Source archive | Query | Matching lines | ahi | rg | rg sorted by path |
| --- | --- | ---: | ---: | ---: | ---: |
| ahi | Literal | 34 | 6.46 | 12.46 | 11.14 |
| ahi | Regex | 250 | 5.23 | 12.96 | 11.43 |
| ahi-desktop | Literal | 3 | 0.75 | 7.84 | 5.87 |
| ahi-desktop | Regex | 3 | 0.70 | 9.20 | 6.68 |

The comparison used nine observations after three warmups. ahi's optimized timing fixture measures the search and result rendering. The ripgrep 15.1 measurements include starting the executable and collecting its output. A separate loopback check compared the contents returned by ahi with ripgrep by filename and line number. All four queries returned the same source lines. Cold-cache and large-tree performance remain unmeasured.

To repeat the comparison, point `AHI_TIMING_ROOT` at a tracked archive and run `cargo test --release --lib tools::timing -- --ignored --nocapture`. In the same archive, run `rg --no-config --hidden --no-require-git --max-filesize 2M --color never -n --no-heading -F 'fn main' .`. For the regex, replace the literal arguments with `-g '*.rs' 'pub\s+fn\s+\w+' .`. Add `--sort path` for the sorted comparison.
