# `ahi-hdl`

Standalone, agent-friendly read-only CLI over [`ahi-tools-hdl`](../ahi-tools-hdl) and [`ahi-tools-ip`](../ahi-tools-ip) for inspecting VCD waveforms, Yosys/Verilator netlists & clock domains, CMSIS-SVD/YAML/JSON register maps, Vivado/Quartus/Yosys/nextpnr reports, SystemVerilog units, and read-only IP manifests.

Load into `ahi` as a Tier 2 CLI pack via `cli_packs: [operator/ahi-hdl]` (see `examples/clis/ahi-hdl.yaml`).
