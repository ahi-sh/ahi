# `ahi-signal`

Standalone, agent-friendly read-only CLI over [`ahi-tools-signal`](../ahi-tools-signal) for inspecting DSP captures (`.npy`, `.csv`, `.cf32`, `.cs16`, `.f32`, `.i16`, `.hex`), Hann-windowed FFT peaks, golden-vs-candidate alignment, fixed-point quantization/bit-growth checks, `.pcap`/`.pcapng` summaries, and bitfield/CRC/LFSR frame decoding and diffing.

Designed to be loaded into `ahi` as a Tier 2 CLI pack via `cli_packs: [operator/ahi-signal]` (see `examples/clis/ahi-signal.yaml`).
