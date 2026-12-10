# `ahi-ip`

Deterministic, offline-first Verilog and SystemVerilog IP core manager for [`ahi`](https://github.com/ahi-sh/ahi).

## Features

- **Typed manifest (`ahi.ip.toml`):** explicit `[sources]` (`packages`, `interfaces`, `rtl`, `include_dirs`, `defines`, `sim_only`, `formal`), vendor `[constraints]`, typed `[parameters]`, `[features]`, and pinned `[dependencies]`.
- **Topological DAG resolver:** cycle detection, single-version enforcement, feature propagation, and strict compilation order (`packages` → `interfaces` → leaf RTL → parent RTL).
- **SystemVerilog global-namespace guard:** scans resolved `.sv`/`.v` units via `ahi-tools-hdl` to reject colliding top-level `module`/`package`/`interface`/`program`/`checker` names across cores and flag out-of-order `import` statements.
- **Deterministic SHA-256 lockfile (`ahi.ip.lock`):** hashes every manifest and resolved source/constraint file for offline reproducibility.
- **Native emitters:** Verilator/Icarus `.f`, Yosys `.ys`, Vivado/Quartus `.tcl` (excluding `sim_only`/`formal`), and `compile_ip.json`.
