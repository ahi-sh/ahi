# Domain Tools & Verilog/SystemVerilog IP Manager Architecture

This document defines the crate boundaries, optional Cargo features, tool schemas,
and file formats for `ahi`'s domain analysis tools (`ahi-tools-signal`,
`ahi-tools-hdl`, `ahi-tools-ip`) and Verilog/SystemVerilog IP core manager
(`ahi-ip`).

## After the local runtime

IP, signal and HDL are a separate workstream. Keep the published crates at their current paths and maintain the existing feature combinations during the [local runtime rewrite](STORAGE_FIRST_RUNTIME.md#rewrite-sequence). All four features are enabled by default today. Use `cargo build --locked --no-default-features --bin ahi` to exercise the foundation without them. This leaves the current distribution and workspace membership unchanged.

| Capability | Current boundary | What to preserve for a later experiment |
| --- | --- | --- |
| Signal | [Signal adapter](../src/tools/signal.rs) and `ahi-tools-signal` | Bounded access to large captures and compact results from `inspect_signal`. |
| HDL | [Hardware adapter](../src/tools/hardware.rs) and `ahi-tools-hdl` | The `inspect_hardware` operations and the [repository scanner fallback](../src/tools/repo.rs#L552-L578) when HDL support is absent. |
| IP | [Operator CLI](../src/cli/ip.rs), `ahi-ip` and `ahi-tools-ip` | The separate mutating CLI and read-only IP operations under `inspect_hardware`. The `tools-ip` feature enables `ip`, which also enables `tools-hdl`. |

Do not add a plugin loader, registry, ABI, manifest or new dependency to the foundation. Use `just check-features` to check the feature combinations and disabled-tool behavior. Keep the all-features workspace checks. A missing package cannot make a previously denied call permissible.

### Future tool extension evaluation

Start only after the [local completion criteria](STORAGE_FIRST_RUNTIME.md#when-the-foundation-is-complete) pass. Use one small read-only operation such as `inspect_signal` statistics. Record its compiled-in baseline first. Compare identical inputs, output limits and results across candidate implementations. Measure startup with no extensions, time to first call, repeated-call median and p95, memory, bytes copied and added schema size. Include both a small sample and a large local capture.

Keep policy decisions, path checks, approval, recording and recovery in the runtime. Verify refused paths, cancellation, result limits, missing implementations and interrupted calls. Reject any design that makes a disabled package necessary at startup or lets tool code grant itself access.

Choose a mechanism and a performance budget from those results. Then extend the [package authoring guide](PACKAGE_AUTHORING_GUIDE.md) with a verified example covering implementation, registration, permissions, execution, measurement, upgrade and removal. The current guide covers compiled-in packages only.

## 1. Crate & Feature Topology

All domain crates are pure, `#![forbid(unsafe_code)]`, deny production
`clippy::unwrap_used`, preserve MSRV `1.88`, and reuse only dependencies already
exact-pinned in the root `Cargo.toml` (`serde`, `serde_json`, `quick-xml`,
`toml`, `sha2`).

```text
crates/
├── ahi-policy/          # required: BuiltinTool, ExecutionMode, AuthorizedCall (feature-independent)
├── ahi-durable/         # required: durable JSONL session store + ledger
├── ahi-agent/           # required: UI-free/HTTP-free runtime contracts, Clock, TraceSink
├── ahi-widgets/         # required: forked ratatui-core widgets
├── ahi-unix/            # required: POSIX unsafe wrappers
├── ahi-win32/           # required: Win32 unsafe wrappers
├── ahi-tools-signal/    # optional [tools-signal]: DSP, IQ, fixed-point, PCAP/bit-frames/CRC
├── ahi-tools-hdl/       # optional [tools-hdl]: SV syntax/index, VCD waveforms, netlist/CDC,
│                        #   SVD/YAML regmaps, Vivado/Quartus/Yosys/nextpnr reports
├── ahi-ip/              # optional [ip]: pure FuseSoC-style IP core manager (ahi.ip.toml,
│                        #   ahi.ip.lock, DAG resolver, SV namespace guard, emitters)
└── ahi-tools-ip/        # optional [tools-ip]: bounded LLM harness-tool wrapper over ahi-ip
```

Root `Cargo.toml` features:

```toml
[features]
default = ["tools-hdl", "tools-signal", "ip", "tools-ip"]
tools-hdl = ["dep:ahi-tools-hdl"]
tools-signal = ["dep:ahi-tools-signal"]
ip = ["dep:ahi-ip", "tools-hdl"]
tools-ip = ["dep:ahi-tools-ip", "ip"]
```

### Policy & Feature-Independence Invariant

`BuiltinTool` in `crates/ahi-policy` is **never** `#[cfg(feature = ...)]`-gated.
`ahi.modes.yaml` / `ahi.tools.yaml` validate identically across slim
(`--no-default-features`) and full builds. When a feature is compiled out, the
runtime omits that tool from model schemas and fails closed with an explicit
diagnostic if called.

## 2. Harness Tool Surface

Every read-only tool is bounded to 64 KiB output and permitted in Plan
(`ExecutionMode::ReadOnly`) mode. Write tools require `action: file_write`,
`AuthorizedCall`, workspace confinement, and `PROTECTED` path enforcement.

| Tool | Action | Plan Mode | Purpose |
| --- | --- | --- | --- |
| `read_file` (extended) | `tool_call` | Yes | Single page (`offset`/`limit`) or multi-slice (`slices: [{offset, limit}]`) |
| `inspect_source` (extended) | `tool_call` | Yes | Adds `operation: "read_symbol"` returning numbered lines for a named declaration |
| `apply_replacement` | `file_write` | No | Atomic multi-file apply of `preview_replacement` (`literal`, `regex`, `structural`) |
| `inspect_signal` | `tool_call` | Yes | `stats`, `compare_golden` (auto-lag + SQNR/EVM), `fft_peaks`, `check_fixed_point`, `decode_frame`, `diff_frames`, `pcap_summary` |
| `inspect_hardware` | `tool_call` | Yes | `waveform_signals`, `waveform_sample`, `waveform_find`, `waveform_diff`, `netlist_trace`, `clock_domains`, `timing_report`, `regmap_lookup`, `regmap_decode`, `ip_graph`, `ip_check`, `ip_emit_preview` |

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
