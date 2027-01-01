//! Local tool bodies only. Use a release build and a quiet machine.
use super::{
    helpers::{walk, Workspace},
    read_file, search_files,
};
use std::{fs, hint::black_box, path::Path, sync::atomic::AtomicBool, thread, time::Instant};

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

fn measure_n(name: &str, warmups: usize, samples: usize, mut operation: impl FnMut()) {
    for _ in 0..warmups {
        operation();
    }
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        operation();
        times.push(start.elapsed().as_nanos());
    }
    times.sort_unstable();
    let median = times[samples / 2];
    let p95 = times[(samples * 95 / 100).min(samples - 1)];
    println!(
        "search_latency {name} median_ms={:.3} p95_ms={:.3} median_ns={median}",
        median as f64 / 1_000_000.0,
        p95 as f64 / 1_000_000.0,
    );
}

fn measure_search_tree(label: &str, root: &Path, warmups: usize, samples: usize) {
    let state = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(
        root,
        &crate::directories::Directories::single_root(state.path().to_path_buf()),
    )
    .unwrap();
    let tree = walk::walk(&workspace, workspace.root(), "").unwrap();
    let files: Vec<&str> = tree.files().collect();
    let total_bytes: u64 = files
        .iter()
        .filter_map(|rel| {
            fs::metadata(workspace.root().join(rel))
                .ok()
                .map(|m| m.len())
        })
        .sum();
    let max_depth = files
        .iter()
        .map(|rel| rel.bytes().filter(|b| *b == b'/').count() + 1)
        .max()
        .unwrap_or(0);
    println!(
        "search_tree {label} files={} total_bytes={} max_depth={} threads={}",
        files.len(),
        total_bytes,
        max_depth,
        workspace.parallelism.min(16),
    );
    let cancel = AtomicBool::new(false);
    measure_n(&format!("{label}_walk"), warmups, samples, || {
        let walked = walk::walk(&workspace, workspace.root(), "").unwrap();
        black_box(walked.len());
    });
    let threads = workspace.parallelism.clamp(1, 16);
    let per_thread = files.len().div_ceil(threads).max(64);
    measure_n(&format!("{label}_resolve_par"), warmups, samples, || {
        let count: usize = thread::scope(|scope| {
            let handles: Vec<_> = files
                .chunks(per_thread)
                .map(|chunk| {
                    let ws = &workspace;
                    scope.spawn(move || chunk.iter().filter(|rel| ws.resolve(rel).is_ok()).count())
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(count, files.len());
        black_box(count);
    });
    measure_n(&format!("{label}_open_read_par"), warmups, samples, || {
        let count: usize = thread::scope(|scope| {
            let handles: Vec<_> = files
                .chunks(per_thread)
                .map(|chunk| {
                    let ws = &workspace;
                    scope
                        .spawn(move || chunk.iter().filter(|rel| ws.open_read(rel).is_ok()).count())
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(count, files.len());
        black_box(count);
    });
    measure_n(
        &format!("{label}_open_walked_par"),
        warmups,
        samples,
        || {
            let count: usize = thread::scope(|scope| {
                let handles: Vec<_> = files
                    .chunks(per_thread)
                    .map(|chunk| {
                        let ws = &workspace;
                        scope.spawn(move || {
                            let mut cursor = ws.read_cursor();
                            chunk
                                .iter()
                                .filter(|rel| cursor.open_walked(rel).is_ok())
                                .count()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).sum()
            });
            assert_eq!(count, files.len());
            black_box(count);
        },
    );
    #[cfg(unix)]
    measure_n(
        &format!("{label}_open_walked_stacked_par"),
        warmups,
        samples,
        || {
            let count: usize = thread::scope(|scope| {
                let handles: Vec<_> = files
                    .chunks(per_thread)
                    .map(|chunk| {
                        let ws = &workspace;
                        scope.spawn(move || {
                            let mut cursor = ws.read_cursor();
                            chunk
                                .iter()
                                .filter(|rel| cursor.open_walked_stacked(rel).is_ok())
                                .count()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).sum()
            });
            assert_eq!(count, files.len());
            black_box(count);
        },
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let dir = ahi_unix::directory::Directory::open(workspace.root()).unwrap();
        measure_n(
            &format!("{label}_open_file_only_par"),
            warmups,
            samples,
            || {
                let count: usize = thread::scope(|scope| {
                    let handles: Vec<_> = files
                        .chunks(per_thread)
                        .map(|chunk| {
                            let d = &dir;
                            scope.spawn(move || {
                                chunk
                                    .iter()
                                    .filter(|rel| d.open_file(Path::new(rel)).is_ok())
                                    .count()
                            })
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap()).sum()
                });
                assert_eq!(count, files.len());
                black_box(count);
            },
        );
    }
    measure_n(&format!("{label}_search_miss"), warmups, samples, || {
        let query = search_files::Query {
            extract: None,
            cancel: &cancel,
            pattern: concat!("ZZZ_NO_MATCH_", "SENTINEL_987654321"),
            literal: true,
            ignore_case: false,
            glob: None,
            compiled_glob: None,
            limit: search_files::DEFAULT_LIMIT,
            context: 0,
        };
        let (out, shown) = search_files::run(&workspace, workspace.root(), "", &query).unwrap();
        assert_eq!(shown, 0);
        black_box(out);
    });
    measure_n(&format!("{label}_search_hit"), warmups, samples, || {
        let query = search_files::Query {
            extract: None,
            cancel: &cancel,
            pattern: "Workspace::open",
            literal: true,
            ignore_case: false,
            glob: None,
            compiled_glob: None,
            limit: search_files::DEFAULT_LIMIT,
            context: 0,
        };
        let (out, shown) = search_files::run(&workspace, workspace.root(), "", &query).unwrap();
        black_box((out, shown));
    });
}

#[test]
#[ignore = "manual release-mode search latency measurements"]
fn search_latency() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    measure_search_tree("repo_ahi", repo, 2, 11);

    let synth = tempfile::tempdir().unwrap();
    let root = synth.path();
    let body = "pub fn compute(value: usize) -> usize {\n    let next = value.wrapping_mul(31).wrapping_add(7);\n    next ^ (next >> 3)\n}\n".repeat(4);
    // 50 * 10 * 5 * 20 = 50,000 files at depth 4 (~24 MiB total).
    for a in 0..50 {
        for b in 0..10 {
            for c in 0..5 {
                let dir = root.join(format!("pkg_{a:02}/mod_{b:02}/sub_{c:02}"));
                fs::create_dir_all(&dir).unwrap();
                for f in 0..20 {
                    let path = dir.join(format!("file_{f:02}.rs"));
                    if a == 25 && b == 5 && c == 2 && f == 10 {
                        fs::write(&path, format!("{body}// Workspace::open sentinel\n")).unwrap();
                    } else {
                        fs::write(&path, &body).unwrap();
                    }
                }
            }
        }
    }
    measure_search_tree("synth_50k", root, 1, 7);
}
