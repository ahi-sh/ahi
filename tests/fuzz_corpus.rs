//! Deterministic CI replay of committed `fuzz/corpus/` seeds plus adversarial
//! boundary inputs against every public fuzz target entry point.
//!
//! This ensures `fuzz/` seed corpora and parser panic-freedom never rot in
//! ordinary CI runs without requiring a nightly libFuzzer sanitizer toolchain.

use std::fs;
use std::path::{Path, PathBuf};

fn corpus_files(target: &str) -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/corpus")
        .join(target);
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("dir entry").path();
        if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    assert!(
        !files.is_empty(),
        "expected at least one seed in {}",
        dir.display()
    );
    files
}

fn adversarial_bytes() -> Vec<Vec<u8>> {
    vec![
        Vec::new(),
        vec![0u8; 64],
        vec![0xff, 0xfe, 0xfd, 0x80],
        b"---\n&a [*a, *a]\n".to_vec(),
        b"a: {b: {c: {d: {e: [1,2,3]}}}}\n".to_vec(),
        "../\0/\u{202e}evil\\\r\n".as_bytes().to_vec(),
        format!("{{\"elapsed_ms\":{}}}", u64::MAX).into_bytes(),
        "a/".repeat(256).into_bytes(),
    ]
}

#[test]
fn fuzz_corpus_parse_config_never_panics() {
    for path in corpus_files("parse_config") {
        let bytes = fs::read(&path).expect("read seed");
        let _ = ahi::precommit::config::parse_config_bytes(&bytes);
    }
    for bytes in adversarial_bytes() {
        let _ = ahi::precommit::config::parse_config_bytes(&bytes);
    }
}

#[test]
fn fuzz_corpus_parse_hook_policy_never_panics() {
    for path in corpus_files("parse_hook_policy") {
        let text = fs::read_to_string(&path).expect("read seed");
        let _ = ahi::precommit::policy::parse_policy_str(&text, "corpus");
    }
    for bytes in adversarial_bytes() {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let _ = ahi::precommit::policy::parse_policy_str(text, "adversarial");
        }
    }
}

#[test]
fn fuzz_corpus_normalize_paths_preserves_idempotence_and_never_panics() {
    for path in corpus_files("normalize_paths") {
        let text = fs::read_to_string(&path).expect("read seed");
        for line in text.lines() {
            if let Some(norm) = ahi_policy::normalize_relative_path(line) {
                assert_eq!(ahi_policy::normalize_relative_path(&norm), Some(norm));
            }
            if let Some(host) = ahi_policy::normalize_host_path(line) {
                assert_eq!(ahi_policy::normalize_host_path(&host), Some(host));
            }
            let _ = ahi_policy::valid_rule_id(line);
        }
    }
    for bytes in adversarial_bytes() {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            if let Some(norm) = ahi_policy::normalize_relative_path(text) {
                assert_eq!(ahi_policy::normalize_relative_path(&norm), Some(norm));
            }
            if let Some(host) = ahi_policy::normalize_host_path(text) {
                assert_eq!(ahi_policy::normalize_host_path(&host), Some(host));
            }
            let _ = ahi_policy::valid_rule_id(text);
        }
    }
}

#[test]
fn fuzz_corpus_durable_presentation_never_panics() {
    for path in corpus_files("durable_presentation") {
        let bytes = fs::read(&path).expect("read seed");
        let parsed = serde_json::from_slice::<ahi_durable::ToolPresentation>(&bytes);
        assert!(parsed.is_ok(), "seed {} should parse", path.display());
    }
    for bytes in adversarial_bytes() {
        let _ = serde_json::from_slice::<ahi_durable::ToolPresentation>(&bytes);
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let _ = ahi_agent::parse_selection(text);
            let _ = ahi_agent::Protocol::parse(text);
            let _ = ahi_agent::ThinkingLevel::parse(text);
        }
    }
}
