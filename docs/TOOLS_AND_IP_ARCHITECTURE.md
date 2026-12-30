# Domain Tools & Verilog/SystemVerilog IP Manager Architecture

This document defines the crate boundaries, standalone loadable Tier 2 CLI
binaries (`ahi-signal`, `ahi-hdl`, `ahi-ip`, `ahi-pdf`), and file formats for
`ahi`'s domain analysis libraries (`ahi-tools-signal`, `ahi-tools-hdl`,
`ahi-tools-ip`) and Verilog/SystemVerilog IP core manager (`ahi-ip`).

## Loadable Tier 2 CLI Architecture

Domain analyzers, PDF inspection, IP management, and third-party language
analyzers (`ast-grep`, `rust-analyzer`, `ty`, `verilator`) are **not** compiled
into the base `ahi` executable. Base `ahi` retains only the 14 core in-process
workspace/runtime tools (`read_file`, `list_dir`, `find_files`, `search_files`,
`edit_file`, `edit_files`, `edit_lines`, `write_file`, `workspace_checkpoint`,
`git_inspect`, `plan_scratch`, `run_command`, `delegate`, `load_skill`).

Domain capabilities ship as standalone binaries in the companion `ahi-sh/tools`
repository paired with `version: 2` CLI pack manifests (copies shown under
`examples/clis/`):

| Capability | Binary (`ahi-sh/tools`) | Pack manifest example |
| --- | --- | --- |
| Signal | `ahi-signal` (`tools/ahi-signal` + `crates/ahi-tools-signal`) | [ahi-signal.yaml](../examples/clis/ahi-signal.yaml) |
| HDL | `ahi-hdl` (`tools/ahi-hdl` + `crates/ahi-tools-hdl`, `crates/ahi-tools-ip`) | [ahi-hdl.yaml](../examples/clis/ahi-hdl.yaml) |
| IP | `ahi-ip` (`tools/ahi-ip` + `crates/ahi-ip`) | [ahi-ip.yaml](../examples/clis/ahi-ip.yaml) |
| PDF | `ahi-pdf` (`tools/ahi-pdf`) | [ahi-pdf.yaml](../examples/clis/ahi-pdf.yaml) |

Operator packs live under `<config>/clis/<name>.yaml` (`operator/<name>`) and
repository packs under `<workspace>/.ahi/clis/<name>.yaml` (`repo/<name>`).
Discovery never grants permission: a mode in `ahi.modes.yaml` explicitly opts
in via `cli_packs:` and may only narrow (`read_only_only`, `working_dirs`,
`extra_deny`). Policy decisions, exact-argv `--help` introspection, `command_sha256`
verification, approvals, recording, and recovery remain in `ahi`. For the
language-agnostic out-of-repo CLI-to-tool contract (`--ahi-manifest`,
`ahi tools pack inspect|install`, `expose: tools`, and `envelope_v1`), see
[CLI_TOOL_INTERFACE.md](CLI_TOOL_INTERFACE.md).

## 1. Crate Topology

All library and CLI crates are `#![forbid(unsafe_code)]`, deny production
`clippy::unwrap_used`, preserve MSRV `1.88`, and reuse only exact-pinned
workspace dependencies.

```text
# ahi-sh/ahi (core harness workspace)
crates/
├── ahi-policy/          # core: BuiltinTool (14 core tools), ExecutionMode, AuthorizedCall
├── ahi-durable/         # core: durable JSONL session store + ledger
├── ahi-agent/           # core: UI-free/HTTP-free runtime contracts, Clock, TraceSink
├── ahi-widgets/         # core: forked ratatui-core widgets
├── ahi-unix/            # core: POSIX unsafe wrappers
└── ahi-win32/           # core: Win32 unsafe wrappers

# ahi-sh/tools (companion loadable Tier 2 CLI repository; zero ahi crate deps)
crates/
├── ahi-tools-signal/    # library: pure DSP, IQ, fixed-point, PCAP/bit-frames/CRC
├── ahi-tools-hdl/       # library: pure SV syntax/index, VCD, netlist/CDC, regmaps, reports
├── ahi-ip/              # library: pure offline-first IP core manager
└── ahi-tools-ip/        # library: bounded read-only inspection layer over ahi-ip
tools/
├── ahi-signal/          # standalone CLI binary: `ahi-signal`
├── ahi-hdl/             # standalone CLI binary: `ahi-hdl`
├── ahi-ip/              # standalone CLI binary: `ahi-ip`
└── ahi-pdf/             # standalone CLI binary: `ahi-pdf`
```

## 2. Core Harness Tool Surface

Base `ahi` exposes 14 compiled-in tools. Read-only tools are bounded to 64 KiB
output and permitted in Plan (`ExecutionMode::ReadOnly`) mode. Write tools
require `action: file_write`, `AuthorizedCall`, workspace confinement, and
`PROTECTED` path enforcement. Loadable Tier 2 CLIs run through `run_command`
under `cli_tools` / `cli_packs` (see [cli-inspect.yaml](../examples/modes/cli-inspect.yaml)).

## 3. `ahi-ip` Manifest (`ahi.ip.toml`) & Lockfile (`ahi.ip.lock`)

`ahi-ip` is a pure, offline-first IP core manager (no LLM concepts inside
`ahi-ip`; bounded tool rendering lives in `ahi-tools-ip`).

### Manifest Schema (`ahi.ip.toml`)

```toml
[package]
name = "dsp-fir"
version = "0.2.0"
license = "MIT"
standard = "sv2012" # v2005 | sv2012 | sv2017
top = "dsp_fir_top"

[sources]
packages = ["rtl/dsp_fir_pkg.sv"]
interfaces = ["rtl/axis_if.sv"]
rtl = ["rtl/dsp_fir_top.sv"]
include_dirs = ["rtl/inc"]
defines = ["DSP_SATURATE=1"]
sim_only = ["tb/dsp_fir_tb.sv"]
formal = ["formal/dsp_fir_props.sv"]

[constraints]
xilinx = ["xdc/timing.xdc"]

[features]
default = []
sim = []
formal = []
axi4_lite = []

[parameters]
TAPS = { type = "int", default = "32", min = 1, max = 512 }
DATA_W = { type = "int", default = "16", min = 8, max = 32 }

[dependencies]
common-fifo = { path = "../common-fifo" }
```

### Static Verification & Emitters

- **Topological DAG order:** `packages` -> `interfaces` -> leaf `rtl` -> parent `rtl`; cycles and version conflicts fail at resolve time.
- **SV global-namespace guard:** parses every resolved source with `ahi-tools-hdl` and refuses duplicate `module`, `package`, `interface`, or `program` declarations across cores.
- **Offline integrity (`--locked`):** `ahi.ip.lock` records per-file SHA-256 digests and resolved order; `ahi ip check --locked` verifies every file without network access.
- **Deterministic emitters:** `.f` (Verilator/Icarus/VCS/Questa), `.ys` (Yosys), `.tcl` (Vivado/Quartus, separating RTL, constraints, and excluding `sim_only`/`formal`), and `compile_ip.json` (feeding `inspect_build_context` and `ahi-tools-hdl`).
