# `ahi` CLI-to-Tool Interface (v1)

This specification defines the language-agnostic contract that lets any
standalone CLI binary — in this repository, in separate `ahi-sh/*`
repositories, or in third-party repositories (Rust, Python, Go, Zig, shell) —
plug into `ahi` as a loadable Tier 2 tool without compiling into the base `ahi`
executable or depending on any `ahi` Rust crate.

It borrows the model-facing ergonomics of Pi (`pi.dev`) extensions (`name`,
`label`, `description`, `prompt_snippet`, typed JSON Schema `parameters`, and
split LLM `content` vs. human-facing `summary`/`details`) while keeping `ahi`'s
process isolation and policy-first invariants:

- **Separate OS process, never in-process plugin code:** Direct `argv`, no
  shell, scrubbed environment, timeout, process-group kill, stream caps, and
  composable OS containment.
- **Discovery never grants authority:** A manifest on disk or emitted by
  `--ahi-manifest` only *describes* a CLI. `ahi.modes.yaml`, `ahi-policy`,
  operator approvals, `command_sha256`, and `PROTECTED` path checks remain the
  sole authority.
- **Zero subprocesses at `ahi` startup:** `ahi` reads static manifests only;
  operators run `ahi tools pack inspect` / `install` explicitly out of band.

---

## 1. Out-of-Band Manifest Discovery (`--ahi-manifest`)

A conforming CLI binary supports one offline, side-effect-free discovery flag:

```sh
<program> --ahi-manifest
```

Contract:
- Exits `0` with **zero** network access, auth, or filesystem writes.
- Emits a valid UTF-8 YAML (or JSON) pack manifest of at most **32 KiB** on
  `stdout`, with no banners or ANSI color codes.
- Operators inspect and install the manifest explicitly:
  ```sh
  ahi tools pack inspect ahi-pdf
  ahi tools pack install ahi-pdf --write
  ahi tools pack install ./scripts/my-tool --pin --write
  ```
- Installed operator manifests live under `<config_dir>/clis/<name>.yaml`
  (referenced as `operator/<name>`). Repository-local manifests live under
  `<workspace>/.ahi/clis/<name>.yaml` (referenced as `repo/<name>`, symlinks
  refused).
- Third-party CLIs that do not implement `--ahi-manifest` (`ast-grep`, `cargo`,
  `ty`, `verilator`) use hand-written manifests in the exact same directory.

---

## 2. Pack Manifest Schema (`version: 1` or `version: 2`)

Version `1` manifests remain supported. Version `2` adds optional
`output_protocol` and Pi-style `tools:` projections.

```yaml
version: 2
name: ahi-pdf
program: ahi-pdf
summary: Inspect, read, and search local PDF datasheets, manuals, and reports
introspect: true
output_protocol: envelope_v1   # optional: "plain" (default) | "envelope_v1"
read_only:
  - inspect
  - read
  - search
ask: []
deny: []
working_dirs:
  - .
toolchain_env: []
# command_sha256: "<64 lowercase hex>" # optional pin for workspace-relative program

tools:
  - name: pdf_inspect
    label: PDF Inspect
    description: Show PDF metadata, physical page count, bookmark outline, and page-1 preview.
    prompt_snippet: Use pdf_inspect first to check PDF page count and bookmark outline.
    effect: read_only          # "read_only" (default) | "mutate" (advisory; policy still governs)
    parameters:
      type: object
      required: [path]
      additionalProperties: false
      properties:
        path:
          type: string
          format: workspace_path
          description: Workspace-relative path to the local PDF file.
    argv:
      - inspect
      - "{path}"
```

### Parameter Types & Security-Enforced Formats

Projected tool `parameters` use a strict JSON Schema subset (`type: object`,
`additionalProperties: false`):

- Scalar types: `string`, `integer`, `number`, `boolean`, plus `array` of
  scalars (`items: { type: string | integer | number | boolean }`).
- Optional constraints: `enum`, `minimum`, `maximum`, `minItems`, `maxItems`.
- Security-enforced `string` formats checked **before spawn** by `ahi`:
  - `format: workspace_path`: lexically normalized via
    `normalize_relative_path` (refuses `..`, absolute paths, control/invisible
    chars) and evaluated against explicit `deny.files` rules (`read_file`)
    before spawning.
  - `format: workspace_write_path`: all `workspace_path` checks plus refusal of
    `PROTECTED` paths (`AGENTS.md`, `ahi.modes.yaml`, `.git`, `.ahi`, etc.) and
    explicit `file_write` deny rules.

### Declarative `argv` Templates

Every projected tool renders concrete `argv` tokens without a shell:

- Literal token: `"inspect"`, `"--json"`
- Required positional substitution: `"{path}"` (expands to the string value of
  parameter `path`)
- Flag binding: `{ flag: "--pages", from: pages }`
  - Omitted when the parameter is absent.
  - For `boolean`: emits `[flag]` when `true`, omits when `false`.
  - For `array`: emits `[flag, item]` for each element.
  - For scalars (`string`, `integer`, `number`): emits `[flag, value]`.

Every rendered invocation `[program, ...tokens]` is still evaluated by
`ahi-policy` (`ActionKind::Command` / `SshCommand`), subject to `approve` /
`ask` / `deny`, `working_dirs`, `command_sha256`, timeouts, and durable audit
recording.

---

## 3. Mode Exposure (`ahi.modes.yaml` v2)

Operators control whether a loaded pack stays compact inside `run_command` or
projects first-class typed schemas into the model's `tools[]`:

```yaml
version: 2
default_mode: docs-inspect
modes:
  docs-inspect:
    allow:
      tools: [read_file, list_dir, find_files, search_files]
    cli_packs:
      - id: operator/ahi-pdf
        expose: tools                  # "command" (default) | "tools" | [pdf_inspect, pdf_read]
        read_only_only: true
    deny:
      files:
        - tools: [read_file, search_files]
          paths: [.env, secrets]
```

- `expose: command` *(default)*: advertises a one-line summary in `run_command`
  (~100 B); the model discovers flags on demand via exact-argv `--help`.
- `expose: tools`: projects all policy-permitted `tools:` declared by the pack
  as first-class provider tool schemas and injects their `prompt_snippet` lines
  into system guidance. Denied or stripped tools are never advertised.
- `expose: [tool_a, tool_b]`: cherry-picks a subset of projected tools.

---

## 4. Optional Structured Result Envelope (`envelope_v1`)

When a manifest sets `output_protocol: envelope_v1`, `ahi` injects:

```text
AHI_TOOL_PROTOCOL=1
```

into the child's scrubbed environment (without adding any extra CLI flag).

When `AHI_TOOL_PROTOCOL=1` is present and the command succeeds (exit `0`), a
conforming CLI prints one JSON object to `stdout` (naturally within `run_command`'s
32 KiB stream cap):

```json
{
  "version": 1,
  "content": "...compact text or JSON returned to the model...",
  "summary": "datasheet.pdf: 24 pages, 12 bookmarks",
  "details": { "pages": 24, "bookmarks": 12 }
}
```

- `version` *(required integer)*: must be `1`.
- `content` *(required string)*: sent to the model as the tool result.
- `summary` *(optional string)*: concise human-facing line shown in TUI /
  session history.
- `details` *(optional JSON value)*: structured human-facing metadata retained
  in `ToolDetail::Command` (never sent to the model).
- On non-zero exit, truncated output, or non-envelope stdout, `ahi` falls back
  cleanly to standard bounded `exit N / stdout / stderr`.

---

## 5. Building External Tool Repos with `ahi dev`

Because this interface requires zero Rust crate dependency on `ahi`, standalone
tools (`ahi-pdf`, `ahi-signal`, `ahi-hdl`, `ahi-ip`, or custom CLIs in any
language) can live in separate repositories (e.g. `ahi-sh/ahi-pdf`), build
deterministically inside `ahi dev` containers, and ship a binary implementing:

1. Standard offline `--help`, `<subcmd> --help`, `--version`, no-TTY direct `argv`.
2. `--ahi-manifest` emitting a valid `version: 2` pack manifest.
3. Optional `AHI_TOOL_PROTOCOL=1` `envelope_v1` JSON output.
