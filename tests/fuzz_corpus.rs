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

#[cfg(any(feature = "tools-signal", feature = "tools-hdl", feature = "ip"))]
fn domain_adversarial_inputs() -> Vec<Vec<u8>> {
    let mut inputs = adversarial_bytes();
    for path in corpus_files("domain_parsers") {
        inputs.push(fs::read(&path).expect("read domain fuzz seed"));
    }
    inputs.extend([
        // Truncated NPY v1 and v2 magic headers
        b"\x93NUMPY\x01\x00\xff\xff{'descr':'<c8'}".to_vec(),
        b"\x93NUMPY\x02\x00\x01\x00\x00\x00".to_vec(),
        // Truncated classic PCAP and PCAPNG magic headers
        [0xd4, 0xc3, 0xb2, 0xa1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff].to_vec(),
        [0x0a, 0x0d, 0x0d, 0x0a, 28, 0, 0, 0, 0x4d, 0x3c, 0x2b, 0x1a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].to_vec(),
        // Malformed VCD with huge/corrupt vector and timestamp
        b"$var wire 999999 ! big $end\n$enddefinitions $end\n#99999999999999999999999999\nb10xz !\n".to_vec(),
        // Deeply nested / broken SVD XML
        b"<device><peripherals><peripheral derivedFrom=\"SELF\"><name>SELF</name><register><field><bitRange>[999:0]</bitRange></field></register></peripheral></peripherals></device>".to_vec(),
        // Malformed SystemVerilog with unterminated comment & string
        b"module foo /* unterminated\n`include \"unterminated\nimport ::;\n".to_vec(),
        // Malformed TOML / IP manifest
        b"[package]\nname = \"\"\nversion = \"\"\n[dependencies]\na = { git = \"x\", path = \"y\" }\n".to_vec(),
    ]);
    inputs
}

#[cfg(feature = "tools-signal")]
#[test]
fn fuzz_corpus_signal_parsers_never_panic() {
    use ahi_tools_signal::{
        decode_frame, diff_frames, parse_capture, pcap_summary, CaptureFormat, HexParseOptions,
    };
    let formats = [
        CaptureFormat::Npy,
        CaptureFormat::Csv,
        CaptureFormat::Cf32,
        CaptureFormat::Cs16,
        CaptureFormat::F32,
        CaptureFormat::I16,
        CaptureFormat::Hex,
    ];
    for bytes in domain_adversarial_inputs() {
        for fmt in formats {
            let _ = parse_capture(&bytes, fmt, Some(HexParseOptions::default()));
        }
        let _ = pcap_summary(&bytes, 10);
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let _ = decode_frame(text, &[], None, None);
            let _ = diff_frames(text, text);
        }
    }
}

#[cfg(feature = "tools-hdl")]
#[test]
fn fuzz_corpus_hdl_parsers_never_panic() {
    use ahi_tools_hdl::{
        clock_domains, netlist_trace, param_matrix, parse_report, regmap_decode, regmap_lookup,
        scan_sv_source, waveform_find, waveform_sample, waveform_signals, FindCondition, Radix,
        TraceDirection,
    };
    for bytes in domain_adversarial_inputs() {
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let _ = waveform_signals(text, None, 20);
        let _ = waveform_sample(text, &["m.c".into()], 0, None, None, Radix::Hex, 10);
        let _ = waveform_find(text, "c", &FindCondition::XOrZ, 0, 10);
        let _ = netlist_trace(text, None, "sig", TraceDirection::Both, 3);
        let _ = clock_domains(text, None);
        let _ = param_matrix(text, None);
        let _ = regmap_lookup(text, "0x0", 10);
        let _ = regmap_decode(text, "REG", "0x1");
        let _ = parse_report(text, None);
        let _ = scan_sv_source(text);
    }
}

#[cfg(feature = "ip")]
#[test]
fn fuzz_corpus_ip_manifest_and_lockfile_parsers_never_panic() {
    for bytes in domain_adversarial_inputs() {
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let _ = ahi_ip::IpManifest::parse_str(text);
        let _ = ahi_ip::IpLockfile::parse_str(text);
    }
}
