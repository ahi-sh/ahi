//! Local tool bodies only. Use a release build and a quiet machine.
use super::{helpers::Workspace, read_file};
use std::{fs, hint::black_box, time::Instant};

fn measure(name: &str, mut operation: impl FnMut()) {
    for _ in 0..3 {
        operation();
    }
    let mut times = Vec::new();
    for _ in 0..31 {
        let start = Instant::now();
        operation();
        times.push(start.elapsed().as_nanos());
    }
    times.sort_unstable();
    println!(
        "latency {name} median_ns={} p95_ns={}",
        times[15], times[29]
    );
}

#[test]
#[ignore = "manual release-mode latency measurements"]
fn tool_latency() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let workspace = Workspace::open(
        dir,
        &crate::directories::Directories::single_root(dir.join("state")),
    )
    .unwrap();
    for (name, line, lines) in [
        ("small", "let x = value;\n", 100),
        (
            "source",
            "    let value = entries.get(index).copied().unwrap_or_default();\n",
            131072,
        ),
        ("records", "id,1234\n", 1048576),
    ] {
        fs::write(dir.join(name), line.repeat(lines)).unwrap();
        for (part, offset) in [("start", 1), ("middle", lines / 2)] {
            measure(&format!("{name}_{part}"), || {
                let (text, shown) =
                    read_file::run(&workspace, name, Some(offset), Some(40)).unwrap();
                assert_eq!(shown, 40);
                black_box(text);
            });
        }
        let slices = [1, lines / 2, lines - 20].map(|offset| read_file::ReadSlice {
            offset,
            limit: Some(10),
        });
        measure(&format!("{name}_slices"), || {
            let (text, shown) =
                read_file::run_slices(&workspace, name, &slices, read_file::MAX_BYTES).unwrap();
            assert_eq!(shown, 30);
            black_box(text);
        });
    }
    #[cfg(unix)]
    {
        use super::run_command;
        use std::sync::atomic::AtomicBool;
        let argv = ["printf".to_owned(), "ready".to_owned()];
        measure("command_printf", || {
            let (_, report, out) = run_command::run(
                &argv,
                dir,
                10,
                &[],
                false,
                None,
                &AtomicBool::new(false),
                |_| {},
            )
            .unwrap();
            assert_eq!(report.exit_code, Some(0));
            assert_eq!(out.stdout, "ready");
        });
    }
}
