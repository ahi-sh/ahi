use super::*;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn discovered_names_cannot_be_replaced_by_file_or_ancestor_symlinks() {
    let root = crate::fixture_directory::create_unique_fixture_directory("search-open-races");
    let outside = crate::fixture_directory::create_unique_fixture_directory("search-open-outside");
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("nested/data.txt"), "needle inside\n").unwrap();
    fs::write(outside.join("data.txt"), "needle SECRET\n").unwrap();
    fs::create_dir(root.join("state")).unwrap();
    fs::write(root.join("state/secret.txt"), "needle STATE\n").unwrap();
    let workspace = Workspace::open(
        &root,
        &crate::directories::Directories::single_root(root.join("state")),
    )
    .unwrap();
    let directory = ahi_unix::directory::Directory::open(workspace.root()).unwrap();
    let tree = walk::walk(&workspace, workspace.root(), "").unwrap();
    let candidate = tree
        .files()
        .find(|name| *name == "nested/data.txt")
        .unwrap();
    let regex = Regex::new("needle").unwrap();
    let budget = AtomicU64::new(SCAN_BUDGET);
    let mut scanner = Scanner::new(&workspace, &regex, &budget, 0, DEFAULT_LIMIT);
    match scanner.scan(candidate) {
        FileResult::Hits(hits) => assert_eq!(hits.rendered, "nested/data.txt:1:needle inside"),
        _ => panic!("ordinary descendant must be readable"),
    }
    assert_eq!(
        crate::tools::read_file::run(&workspace, candidate, None, None),
        Ok(("[lines 1-1 of 1]\n1 | needle inside\n".into(), 1))
    );
    assert_eq!(
        crate::tools::read_file::run(&workspace, "nested", None, None),
        Err("not a regular file")
    );
    assert_eq!(
        crate::tools::read_file::run(&workspace, "state/secret.txt", None, None),
        Err("path is inside ahi's own directories, which tools cannot read")
    );
    // Deterministic replacement after enumeration, before the tools open.
    fs::remove_file(root.join(candidate)).unwrap();
    symlink(outside.join("data.txt"), root.join(candidate)).unwrap();
    assert!(directory.open_file(Path::new(candidate)).is_err());
    assert!(matches!(scanner.scan(candidate), FileResult::Skipped));
    assert!(crate::tools::read_file::run(&workspace, candidate, None, None).is_err());
    fs::remove_file(root.join(candidate)).unwrap();
    fs::remove_dir(root.join("nested")).unwrap();
    symlink(&outside, root.join("nested")).unwrap();
    assert!(directory.open_file(Path::new(candidate)).is_err());
    assert!(matches!(scanner.scan(candidate), FileResult::Skipped));
    assert!(crate::tools::read_file::run(&workspace, candidate, None, None).is_err());
    assert!(matches!(
        scanner.scan("state/secret.txt"),
        FileResult::Skipped
    ));
    fs::remove_file(root.join("nested")).unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join(candidate), "needle restored\n").unwrap();
    match scanner.scan(candidate) {
        FileResult::Hits(hits) => assert_eq!(hits.rendered, "nested/data.txt:1:needle restored"),
        _ => panic!("failed opens must not poison subsequent reads"),
    }
    assert_eq!(
        crate::tools::read_file::run(&workspace, candidate, None, None),
        Ok(("[lines 1-1 of 1]\n1 | needle restored\n".into(), 1))
    );
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(outside).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn anchored_reads_survive_root_path_replacement_and_reject_traversal() {
    let base = crate::fixture_directory::create_unique_fixture_directory("search-root-race");
    let root = base.join("workspace");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("data.txt"), "original").unwrap();
    let directory = ahi_unix::directory::Directory::open(&root).unwrap();
    fs::rename(&root, base.join("moved")).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(root.join("data.txt"), "replacement").unwrap();
    let mut text = String::new();
    directory
        .open_file(Path::new("data.txt"))
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "original");
    for path in [
        "",
        "..",
        "../workspace/data.txt",
        "/etc/passwd",
        "data.txt/child",
        "bad\0name",
    ] {
        assert!(directory.open_file(Path::new(path)).is_err(), "{path:?}");
    }
    assert!(directory.open_file(Path::new(".")).is_err());
    fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn read_cursor_reuses_directories_rejects_swapped_symlinks_and_recovers() {
    let root = crate::fixture_directory::create_unique_fixture_directory("cursor-reuse");
    let outside = crate::fixture_directory::create_unique_fixture_directory("cursor-outside");
    let state = crate::fixture_directory::create_unique_fixture_directory("cursor-state");
    fs::create_dir_all(root.join("a/b/c/d/e/f/g/h")).unwrap();
    fs::create_dir_all(root.join("a/b/d")).unwrap();
    fs::write(root.join("top.txt"), "top\n").unwrap();
    fs::write(root.join("a/b/c/1.txt"), "one\n").unwrap();
    fs::write(root.join("a/b/c/2.txt"), "two\n").unwrap();
    fs::write(root.join("a/b/c/d/e/f/g/h/deep.txt"), "deep\n").unwrap();
    fs::write(root.join("a/b/d/3.txt"), "three\n").unwrap();
    fs::write(outside.join("2.txt"), "SECRET\n").unwrap();

    let workspace = Workspace::open(
        &root,
        &crate::directories::Directories::single_root(state.clone()),
    )
    .unwrap();
    let mut cursor = workspace.read_cursor();
    let mut stacked = workspace.read_cursor();
    let read_both = |cursor: &mut ReadCursor<'_>, stacked: &mut ReadCursor<'_>, rel: &str| {
        let mut a = cursor.open_walked(rel)?;
        let mut buf_a = String::new();
        a.file.read_to_string(&mut buf_a).unwrap();
        let mut b = stacked.open_walked_stacked(rel)?;
        let mut buf_b = String::new();
        b.file.read_to_string(&mut buf_b).unwrap();
        assert_eq!(buf_a, buf_b);
        Ok::<String, &'static str>(buf_a)
    };

    assert_eq!(
        read_both(&mut cursor, &mut stacked, "a/b/c/1.txt").unwrap(),
        "one\n"
    );
    assert_eq!(
        read_both(&mut cursor, &mut stacked, "a/b/c/2.txt").unwrap(),
        "two\n"
    );
    // Deeper than MAX_CURSOR_DEPTH (6): must work seamlessly.
    assert_eq!(
        read_both(&mut cursor, &mut stacked, "a/b/c/d/e/f/g/h/deep.txt").unwrap(),
        "deep\n"
    );
    // Diverging sibling branch + top-level file.
    assert_eq!(
        read_both(&mut cursor, &mut stacked, "a/b/d/3.txt").unwrap(),
        "three\n"
    );
    assert_eq!(
        read_both(&mut cursor, &mut stacked, "top.txt").unwrap(),
        "top\n"
    );

    // Warm the cache on a/b/c, then swap a/b/c directly for a symlink to outside
    // with no intervening failure. Must NOT read outside/2.txt.
    assert_eq!(
        read_both(&mut cursor, &mut stacked, "a/b/c/1.txt").unwrap(),
        "one\n"
    );
    fs::remove_dir_all(root.join("a/b/c")).unwrap();
    symlink(&outside, root.join("a/b/c")).unwrap();
    assert!(cursor.open_walked("a/b/c/2.txt").is_err());
    assert!(stacked.open_walked_stacked("a/b/c/2.txt").is_err());

    // Replace symlink with a fresh real directory containing a new file.
    fs::remove_file(root.join("a/b/c")).unwrap();
    fs::create_dir(root.join("a/b/c")).unwrap();
    fs::write(root.join("a/b/c/fresh.txt"), "fresh\n").unwrap();
    assert_eq!(
        read_both(&mut cursor, &mut stacked, "a/b/c/fresh.txt").unwrap(),
        "fresh\n"
    );

    // Warm cache on a/b/c again, then replace the directory with a new real
    // directory containing a different file (no intervening failure).
    fs::remove_dir_all(root.join("a/b/c")).unwrap();
    fs::create_dir(root.join("a/b/c")).unwrap();
    fs::write(root.join("a/b/c/replaced.txt"), "replaced\n").unwrap();
    assert_eq!(
        read_both(&mut cursor, &mut stacked, "a/b/c/replaced.txt").unwrap(),
        "replaced\n"
    );

    // Invalid paths and non-regular files are rejected.
    for bad in [
        "",
        ".",
        "..",
        "a/../top.txt",
        "a//b/d/3.txt",
        "a/b/d",
        "bad\0name",
    ] {
        assert!(cursor.open_walked(bad).is_err(), "{bad:?}");
        assert!(stacked.open_walked_stacked(bad).is_err(), "{bad:?}");
    }

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(outside).unwrap();
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn read_cursor_reads_nested_and_deep_files_and_rejects_invalid_paths() {
    let root = crate::fixture_directory::create_unique_fixture_directory("cursor-cross");
    let state = crate::fixture_directory::create_unique_fixture_directory("cursor-cross-state");
    fs::create_dir_all(root.join("a/b/c/d/e/f/g/h")).unwrap();
    fs::create_dir_all(root.join("a/b/d")).unwrap();
    fs::write(root.join("top.txt"), "top\n").unwrap();
    fs::write(root.join("a/b/c/1.txt"), "one\n").unwrap();
    fs::write(root.join("a/b/c/2.txt"), "two\n").unwrap();
    fs::write(root.join("a/b/c/d/e/f/g/h/deep.txt"), "deep\n").unwrap();
    fs::write(root.join("a/b/d/3.txt"), "three\n").unwrap();

    let workspace = Workspace::open(
        &root,
        &crate::directories::Directories::single_root(state.clone()),
    )
    .unwrap();
    let mut cursor = workspace.read_cursor();
    for (rel, expected) in [
        ("a/b/c/1.txt", "one\n"),
        ("a/b/c/2.txt", "two\n"),
        ("a/b/c/d/e/f/g/h/deep.txt", "deep\n"),
        ("a/b/d/3.txt", "three\n"),
        ("top.txt", "top\n"),
    ] {
        let mut opened = cursor.open_walked(rel).unwrap();
        let mut buf = String::new();
        opened.file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, expected);
    }
    for bad in [
        "",
        ".",
        "..",
        "a/../top.txt",
        "a//b/d/3.txt",
        "a/b/d",
        "bad\0name",
    ] {
        assert!(cursor.open_walked(bad).is_err(), "{bad:?}");
    }

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn read_cursor_enforces_excluded_state_dirs_including_case_and_whole_root() {
    let root = crate::fixture_directory::create_unique_fixture_directory("cursor-excluded");
    fs::create_dir(root.join("state")).unwrap();
    fs::write(root.join("state/secret.txt"), "secret\n").unwrap();
    fs::write(root.join("ok.txt"), "ok\n").unwrap();

    let workspace = Workspace::open(
        &root,
        &crate::directories::Directories::single_root(root.join("state")),
    )
    .unwrap();
    let mut cursor = workspace.read_cursor();
    assert!(cursor.open_walked("ok.txt").is_ok());
    assert!(cursor.open_walked("state/secret.txt").is_err());
    #[cfg(any(target_os = "macos", windows))]
    assert!(cursor.open_walked("STATE/secret.txt").is_err());

    // Workspace root itself inside excluded state directory must block everything.
    let inside = Workspace::open(
        &root.join("state"),
        &crate::directories::Directories::single_root(root.join("state")),
    )
    .unwrap();
    let mut inside_cursor = inside.read_cursor();
    assert!(inside_cursor.open_walked("secret.txt").is_err());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn read_cursor_supports_absolute_host_paths_when_enabled() {
    let root = crate::fixture_directory::create_unique_fixture_directory("cursor-host-root");
    let other = crate::fixture_directory::create_unique_fixture_directory("cursor-host-other");
    let state = crate::fixture_directory::create_unique_fixture_directory("cursor-host-state");
    fs::create_dir(other.join("sub")).unwrap();
    fs::write(other.join("sub/a.txt"), "alpha\n").unwrap();
    fs::write(other.join("sub/b.txt"), "beta\n").unwrap();
    let a = crate::tool_policy::normalize_host_path(
        other
            .join("sub/a.txt")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();
    let b = crate::tool_policy::normalize_host_path(
        other
            .join("sub/b.txt")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();

    let mut workspace = Workspace::open(
        &root,
        &crate::directories::Directories::single_root(state.clone()),
    )
    .unwrap();
    // Denied before allow_host_paths.
    let mut cursor = workspace.read_cursor();
    assert!(cursor.open_walked(&a).is_err());

    workspace.allow_host_paths();
    let mut cursor = workspace.read_cursor();
    for (path, expected) in [(&a, "alpha\n"), (&b, "beta\n")] {
        let mut opened = cursor.open_walked(path).unwrap();
        let mut buf = String::new();
        opened.file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, expected);
    }

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(other).unwrap();
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn search_counts_matches_past_limit_handles_multi_hit_lines_and_respects_cancel() {
    let root = crate::fixture_directory::create_unique_fixture_directory("search-fast-paths");
    let state = crate::fixture_directory::create_unique_fixture_directory("search-fast-state");
    let mut body = String::new();
    for line in 1..=25 {
        body.push_str(&format!("hit hit line {line}\n"));
    }
    fs::write(root.join("many.txt"), &body).unwrap();
    let workspace = Workspace::open(
        &root,
        &crate::directories::Directories::single_root(state.clone()),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let query = Query {
        extract: None,
        cancel: &cancel,
        pattern: "hit",
        literal: true,
        ignore_case: false,
        glob: None,
        compiled_glob: None,
        limit: 3,
        context: 1,
    };
    let (out, shown) = run(&workspace, workspace.root(), "", &query).unwrap();
    assert_eq!(shown, 3);
    assert_eq!(
        out,
        "many.txt:1:hit hit line 1\nmany.txt:2:hit hit line 2\nmany.txt:3:hit hit line 3\nmany.txt:4-hit hit line 4\n[22 more matches not shown; raise limit or narrow the path, glob, or pattern]"
    );

    cancel.store(true, Ordering::Relaxed);
    let cancelled = run(&workspace, workspace.root(), "", &query);
    assert_eq!(cancelled, Err("cancelled"));

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(state).unwrap();
}
