# Search source code

Use `search_files` to find text, including comments and strings. Use `search_code` to match syntax across formatting changes. Use `lookup_symbol` when two declarations have the same spelling or a caller uses an alias. Each operation runs on the host serving the turn.

For example, use the following tool arguments to find calls in a Python script. A multiline call matches. A comment containing the same text is only a text-search hit.

```json
{"path":"scripts","language":"python","pattern":"emit($X)","glob":"*.py","limit":20}
```

Structural results are JSON lines ordered by file and source offset. Each contains the matched source, its path, and start and exclusive end positions. Line numbers and UTF-16 columns start at one. To look up the declaration, pass the identifier's position, the enclosing project directory as `path`, and the source filename relative to that directory. Rust lookup accepts a `features` list. Omit it to use the crate defaults or pass an empty list to disable defaults.

## Extract values near a marker

Use `search_files` with `extract` when a value can occur beyond the displayed
part of a line. The example returns station codes on the marker line or
one line on either side.

```json
{"path":"records","glob":"*.ini","pattern":"[station]","literal":true,"context_lines":1,"extract":"code=[A-Z0-9]+","limit":4}
```

With extraction, ahi evaluates the pattern per line. It applies the second
Rust regex to each complete line in the selected windows. Overlapping
windows visit a line once. The first nonempty match on each line produces
`path:line:value`. The `literal` and `ignore_case` flags apply only to the
first pattern. Use `(?i)` in the extraction regex for case-insensitive matching.

Each expression accepts 1 to 512 bytes. The limit counts extracted lines
(default 100, maximum 500). Search skips binary files and files over 2 MiB.
The scan budget is 256 MiB. Display limits still apply to each extracted
value (240 characters) and the response (64 KiB). Check omission notices.
Use `read_file` for the full source line. Extraction uses the existing
search permission and retains no separate copy for later calls.

## Outline a file and trace its entry point

Use `inspect_source` when the question concerns a declaration or the entry point selected by a build. The active file-tool policy must grant the inspection directory. Plan mode can inspect source. Source navigation reads project text or an existing compiler index. It does not launch the inspected application, import its modules, or start a simulation.

```json
{"operation":"outline","language":"python","path":"tools","source":"measure.py"}
```

Read `declarations` in source order. Each row gives a name, declaration kind, enclosing scope and inclusive one-based line range. Pass the returned workspace-relative path to `read_file`. Use `start_line` as its offset and `end_line - start_line + 1` as its limit. If an outline returns `next_offset`, request the same outline with that declaration offset.

For an entry trace, select the invocation or artifact that the developer actually uses. Read the returned steps in order. An unresolved step records where additional configuration, runtime input or a build artifact is necessary.

| Language | Example entry request | Evidence |
| --- | --- | --- |
| Python | `{"operation":"trace_entry_point","language":"python","config":"pyproject.toml","select":"measure"}` | The console script declaration and its callable. Use `argv:["python","measure.py"]` for a standalone script or `argv:["python","-m","device"]` for a module launch. Input-dependent dispatch includes its source expression. |
| Rust | `{"operation":"trace_entry_point","language":"rust","argv":["cargo","run","--bin","controller"]}` | The selected Cargo package manifest, crate root, unconditional main function and a statically resolvable module call. Feature-dependent or ambiguous source requires further evidence. |
| C or C++ | `{"operation":"trace_entry_point","language":"cpp","config":"compile_commands.json","select":"control"}` | A compile-and-link entry for the executable. For separate compilation, pass the final link invocation in `argv`. An embedded entry flag can select a symbol other than `main`. The Clang inspection needs headers inside the granted source scope. |
| Verilog or SystemVerilog | `{"operation":"trace_entry_point","language":"systemverilog","config":"control.tree.json","select":"Top","symbol":"Top.left"}` | A Verilator JSON index and its sibling metadata file identify the elaborated top, each named instance and its module definition. Two instances can have different paths to the same definition. |

Use the build context tool to establish compiler selections, target parameters and the revision associated with captured evidence. [Build context and diagnostics](BUILD_CONTEXT.md)

## Preview a replacement

`preview_replacement` accepts `kind` values `literal`, `regex`, and `structural`. A literal replacement copies each character. A regex replacement supports captures such as `$1`. Structural replacements reuse the metavariables bound by the search. The result is a unified diff. Use the existing edit tools and their write permissions to change a file.

```json
{"path":"scripts","kind":"structural","language":"python","pattern":"emit($X)","replacement":"record($X)"}
```

Search and preview use the harness file walk, including the selected directory's ignore rules, path checks, and sorted filenames. They skip binary, non-UTF-8, and oversized files. Each call reads up to 256 MiB with a 2 MiB limit per file. The default result limit is 100 and the maximum is 500. Output is bounded to 64 KiB. A truncation notice means more results or changes may exist. Narrow the directory or glob to inspect them.

For Python, Rust, C, and C++, structural queries use operator-provided `ast-grep` on the execution host. ahi sends copies of the selected source files to a private temporary directory. The parser receives a fixed configuration and discards its temporary files when the request ends. Pattern grammar matters. ahi parses the pattern on its own before the search, rejects a pattern that contains a syntax error, and names the node kind the pattern parsed as when nothing matches. For example, the C pattern `emit($X)` parses as a `macro_type_specifier` and never matches a call, while `emit($X);` matches a call in statement position only. Set `selector` to a node kind such as `call_expression` to match that part of a contextual pattern wherever it appears: `emit($X);` with the selector also finds `x = emit(2);` and `if (emit(5))`, and a structural preview rewrites the selected part. Use `inside` to require an ancestor anywhere above the match. For example, add `"inside":"impl_item"` to a Rust search for `$X.emit($Y)` to exclude calls in free functions. The same constraint applies to structural replacement previews. See the [ast-grep pattern syntax](https://ast-grep.github.io/guide/pattern-syntax.html) and the [rewrite reference](https://ast-grep.github.io/guide/rewrite-code.html).

For installation commands and checks on the serving host, run `ahi tools setup`. [Source analysis tool setup](ANALYSIS_TOOLS.md)

## Structural search and symbol lookup

Each lookup operates inside the authorized directory. The analyzer reports unavailable input or unsupported configuration to the caller.

| Language | Structural search and preview | Symbol lookup provider and scope |
| --- | --- | --- |
| Python | Match single-line and multiline calls with ast-grep. | ahi starts `ty server` on a private copy of the permitted `.py` and `.pyi` files. The operator supplies `ty` and Python 3 on the serving process’s `PATH`. The Python adapter uses only the standard library. |
| Rust | Use `inside: "impl_item"` for method calls below an impl, including nested expressions. | An operator `rust-analyzer` supporting `lsif --num-threads 1` and a working `rustc`. The selected crate’s edition, entry points, Cargo features, and native or explicit `target` determine the synthetic project. Build scripts and procedural macros do not run. External crate source and configuration produced by build scripts may be unavailable. |
| C and C++ | Use a contextual call pattern and `selector: "call_expression"` for calls in assignments, arguments and return expressions. | Clang analyzes one selected translation unit. Set `config` to a compilation database, `source` to the translation unit, and `select` to its output if several entries match. The compiler reads a private view of authorized project source and headers. Unsupported compiler options or missing SDK headers can make analysis unavailable. |
| Verilog and SystemVerilog | Match named-port instances directly. Use the operator grammar for declarations, statements, system tasks, selectors and ancestor constraints. | Use the selected build’s Verilator JSON tree. Pass its `.tree.json` as `config` and keep the corresponding `.tree.meta.json` beside it. Named port references use the compiler’s port identity. The source files and index must belong to the same checkout and build. |

For example, a separately authorized build can produce the HDL evidence with `verilator --json-only --top-module Top -f target.f --json-only-output target.tree.json --json-only-meta-output target.tree.meta.json`. A lookup on a named port then reads the selected index. Regenerate both files after changing inputs, defines, or file lists.

For HDL structural search, the built-in source matcher works on one module instantiation statement, for example `Child $INSTANCE(.clk($SIGNAL));`. The module name, the instance name, each port or parameter name, and each whole connection expression may be literal text or a metavariable. Named port constraints match in any order among the instance's connections, so `Child $I(.clk($C), .rst($R));` matches an instance that also connects `.d(q)`, and `Child $I(.$PORT(clk));` finds the port a signal drives. A pattern without constraints, `Child $I();`, matches every instance of the module; `$$$` may stand for the remaining connections, and `.*` is matched literally. Named parameter constraints such as `Child #(.WIDTH($W)) $I();` match among the instance's parameter assignments. Positional ports and parameters cannot be constrained, and instance arrays match but cannot be constrained. Expressions compare token by token, so `.clk(a+b)` matches `.clk(a /* sum */ + b)`, and a repeated metavariable must bind the same tokens. Comments, reserved keywords, and text outside a `module` or `interface` never match, and conditional compilation directives inside a connection list are skipped. A statement that declares several instances is reported once when any of them matches. An HDL replacement previews a complete statement. The pattern must describe every connection and parameter of a single instance that is not an array, so the preview preserves details the template does not describe. Search includes connections inside conditional compilation branches. A preview skips a statement containing a conditional directive to preserve the build-specific wiring. For other HDL patterns, ahi runs ast-grep with the operator's SystemVerilog Tree-sitter grammar. Supplying `selector`, `inside`, or `metavariable_prefix` also selects that grammar. Use a contextual pattern when a fragment on its own parses differently. The following query returns only the assignment, including its semicolon. The same assignment inside an interface is excluded.

```json
{"language":"systemverilog","pattern":"module m; assign $DST = $SRC; endmodule","selector":"continuous_assign","inside":"module_declaration"}
```

For a preview, add `"kind":"structural"` and `"replacement":"assign $DST = ~$SRC;"`. A typedef can be searched directly with `typedef enum {RUN, STOP} $TYPE;`. For a Verilog system task, use `module m; initial $display($VALUE); endmodule` with selector `system_tf_call`. For a literal uppercase system task such as `$DISPLAY`, set `"metavariable_prefix":"µ"` and use `µVALUE` for captures in both the pattern and replacement. Search checks source syntax. Use a build-specific Verilator index for elaborated symbol identity. [Grammar setup](ANALYSIS_TOOLS.md) · [SystemVerilog node kinds](https://github.com/gmlarumbe/tree-sitter-systemverilog/blob/306458a919c0409e0ee53d5bf8731eb69915d7d1/src/node-types.json)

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
