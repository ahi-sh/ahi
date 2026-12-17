# Local tool latency

Use two measurements. The Rust test times the tool body after workspace setup. The loopback benchmark times the interval from the scripted tool call to receipt of the next request. This includes policy checks, execution, recording, serialization and local HTTP. It excludes model generation, startup and final answer delivery.

## Release measurements on December 16, 2026

The baseline and candidate included the same profile changes. The candidate also scanned unrequested lines in blocks and woke the command waiter when both output drains finished. Both versions checked the entire file for invalid UTF-8 and NUL bytes. Both waited for the process exit status.

The table shows median milliseconds for middle-page reads of 40 lines and a short command. The source fixture has 131,072 identical 65-byte lines. Each record is eight bytes including the newline. Files were warm and synthetic.

| Case | Tool before | Tool after | Tool speedup | Round before | Round after | Round speedup |
|---|---:|---:|---:|---:|---:|---:|
| 100 short source lines | 0.028 | 0.028 | 1.00× | 10.561 | 10.533 | 1.00× |
| Large source | 2.324 | 0.629 | 3.70× | 18.537 | 14.571 | 1.27× |
| 8 MiB records | 12.177 | 0.606 | 20.10× | 30.089 | 11.815 | 2.55× |
| 32 MiB records | — | — | — | 65.801 | 13.900 | 4.73× |
| 64 MiB records | — | — | — | 113.404 | 17.955 | 6.32× |
| printf | 8.944 | 1.526 | 5.86× | 21.267 | 17.084 | 1.24× |

The 8 MiB record fixture also improved 20.43× at the first page and 20.74× for three disjoint slices. Short lines benefit most because the old code processed every skipped line separately. Small-file latency varied between runs. The measurements do not establish a speedup for live model turns.

## Reproduce

Use a quiet machine and the same build settings. Save the baseline binary outside the target directory before rebuilding. Run the same manual test in both builds. The test needs the latency module and its declaration in both source trees.

```sh
cargo build --locked --release --bin ahi
cargo test --locked --release --lib tools::latency::tool_latency -- --ignored --nocapture
python3 scripts/eval-tool-latency.py /path/to/baseline target/release/ahi
```

The tool test warms each case three times and measures 31 samples. The table uses the median of four run medians per build. Pair order alternated between runs. The loopback script uses two warm-up pairs and 20 measured pairs per case. It alternates order and rejects changed tool output. Keep the two measurement sets separate. Their timing boundaries differ.
