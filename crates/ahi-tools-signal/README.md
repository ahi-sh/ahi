# `ahi-tools-signal`

Pure, zero-IO DSP, fixed-point, IQ capture, and communications framing inspection primitives for [`ahi`](https://github.com/ahi-sh/ahi).

## Capabilities

- **Capture readers:** NumPy `.npy` (v1/v2 real and complex), CSV (real or `I,Q`), raw binary (`.cf32`, `.cs16`, `.f32`, `.i16`), and Verilog `$readmemh` `.hex` (signed/unsigned fixed-point).
- **Signal metrics & spectrum:** sample statistics (DC, RMS, PAPR, clipping), golden-vs-candidate alignment with optimal integer lag, SQNR/EVM, and Hann-windowed radix-2 FFT peak / SFDR / SINAD analysis.
- **Fixed-point analysis:** worst-case L1 bit-growth, guard-bit calculation, quantized FIR coefficients, quantization noise floor, and float-vs-quantized frequency-response error.
- **Comms framing:** classic `.pcap` and `.pcapng` summaries, non-byte-aligned bitfield extraction, parameterized CRC-8/16/32, LFSR verification, and bit-level frame diffing with automatic byte-swap / bit-reversal / polarity-inversion / bit-slip detection.
