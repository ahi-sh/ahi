# Shipped Loadable Tier 2 CLI Pack Manifests

Copy any manifest you want into your operator pack directory
(`~/.config/ahi/clis/<name>.yaml`, loaded as `operator/<name>`) or into a
repository's `.ahi/clis/<name>.yaml` (loaded as `repo/<name>`). For CLIs that
implement `--ahi-manifest` (such as `ahi-pdf`), install them directly with:

```sh
ahi tools pack inspect ahi-pdf
ahi tools pack install ahi-pdf --write
```

Discovery never grants permissions: an `ahi.modes.yaml` mode must explicitly
reference a pack under `cli_packs:` by scoped ID (`operator/<name>` or
`repo/<name>`), and may only narrow its rules (`read_only_only`,
`working_dirs`, `extra_deny`). Modes default to `expose: command` (through
`run_command`) and may opt into `expose: tools` or `expose: [tool_a, ...]` for
`version: 2` manifests. See [CLI_TOOL_INTERFACE.md](../../docs/CLI_TOOL_INTERFACE.md).

## First-Party Standalone Binaries (`ahi-sh/tools`)

First-party domain CLIs live in the companion `ahi-sh/tools` repository (built
deterministically with `ahi dev` and registered via `ahi tools pack install <bin> --write`):

- `ahi-signal.yaml` — `ahi-signal`: DSP captures, FFT peaks, fixed-point checks, PCAP/bit frames
- `ahi-hdl.yaml` — `ahi-hdl`: VCD waveforms, netlists/CDC, SVD/YAML register maps, synthesis reports, SV units, read-only IP inspection
- `ahi-ip.yaml` — `ahi-ip`: Verilog/SystemVerilog IP core manager (`init`, `check`, `tree`, `lock`, `emit`)
- `ahi-pdf.yaml` — `ahi-pdf`: pure-Rust PDF viewer (`inspect`, `read`, `search`)

## Third-Party Toolchains & Analyzers

- `ast-grep.yaml` — structural code search (`run`, `scan`)
- `rust-analyzer.yaml` — Rust LSIF / diagnostics
- `ty.yaml` — Python type checking
- `cargo.yaml` — Rust build, check, test, metadata, fmt
- `git.yaml` — Git inspection (`status`, `diff`, `log`, `show`) with destructive subcommands denied
- `verilator.yaml` — SystemVerilog/Verilog lint and JSON AST dump
