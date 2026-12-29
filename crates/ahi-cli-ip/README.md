# `ahi-ip`

Standalone, offline-first Verilog and SystemVerilog IP core manager CLI over [`ahi-ip`](../ahi-ip).

Supports `init`, `check`, `tree`, `lock`, and `emit` (`verilator-f`, `icarus-f`, `yosys-ys`, `vivado-tcl`, `quartus-tcl`, `compile-ip-json`). Load into `ahi` as a Tier 2 CLI pack via `cli_packs: [operator/ahi-ip]` (see `examples/clis/ahi-ip.yaml`).
