# `ahi-tools-hdl`

Pure, zero-IO hardware design & verification inspection primitives for [`ahi`](https://github.com/ahi-sh/ahi).

## Capabilities

- **SystemVerilog / Verilog scanner (`sv`):** comment- and string-aware extraction of top-level `module`, `package`, `interface`, `program`, `checker`, and `class` declarations, plus `` `include `` and `import` references (shared with `ahi-ip`).
- **Waveforms (`waveform`):** pure-Rust IEEE 1364 VCD parser supporting signal listing, cycle/clock-aligned sampling with `hex`/`bin`/`unsigned`/`signed`/`fixed` formatting, event/X-propagation search, and golden-vs-candidate VCD diffing.
- **Netlist & CDC (`netlist`):** Yosys JSON and Verilator `.tree.json` driver/load tracing, clock-domain extraction, potential CDC crossing detection, and module parameter/port summaries.
- **Register maps (`regmap`):** CMSIS-SVD XML, YAML, and JSON register lookup and raw-hex bitfield decoding with reset comparison.
- **Synthesis & PnR reports (`reports`):** Vivado, Quartus, Yosys, and `nextpnr` timing (WNS/TNS/WHS/THS/Fmax), utilization (LUT/FF/BRAM/DSP), failing paths, and inferred-latch/multi-driver warning extraction.
