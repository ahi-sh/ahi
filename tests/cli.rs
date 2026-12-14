//! CLI behavior that needs a git repository: golden `ahi precommit run` output, and
//! the refusal for hooks this slice does not execute.
//!
//! JSON and SARIF snapshots include the crate version. Comparison substitutes
//! `env!("CARGO_PKG_VERSION")` into that field. Text output is compared as
//! stored. The live command output must still report the crate version.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "support/fixture_directory.rs"]
mod fixture_directory;

fn ahi() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ahi"))
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?} failed");
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn run(dir: &Path, args: &[&str]) -> Output {
    ahi().current_dir(dir).args(args).output().expect("ahi")
}

const CONFIG: &str = "\
repos:
- repo: builtin
  hooks:
  - id: ahi/trailing-whitespace
  - id: ahi/end-of-file
  - id: ahi/merge-conflict
  - id: ahi/large-files
  - id: ahi/case-conflict
  - id: ahi/symlinks
  - id: ahi/check-json
  - id: ahi/check-yaml
  - id: ahi/check-toml
  - id: ahi/trojan-source
  - id: ahi/windows-reserved-names
  - id: ahi/private-key
  - id: ahi/github-actions
  - id: ahi/dockerfile
  - id: ahi/shell-strict
  - id: ahi/committed-dotenv
";

fn fixture() -> PathBuf {
    let dir = fixture_directory::create_unique_fixture_directory("command-line");
    git(&dir, &["init", "-q", "--template="]);
    git(&dir, &["config", "user.email", "ahi@example.com"]);
    git(&dir, &["config", "user.name", "ahi"]);
    git(&dir, &["config", "core.autocrlf", "false"]);
    write(&dir.join(".pre-commit-config.yaml"), CONFIG.as_bytes());
    // Trailing space and no final newline: two checks, one file.
    write(&dir.join("notes.txt"), b"hello \nworld");
    write(
        &dir.join("conflict.txt"),
        b"<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n",
    );
    write(&dir.join("bad.json"), b"{\n");
    write(&dir.join("bad.yml"), b"a: [\n");
    write(&dir.join("bad.toml"), b"a =\n");
    write(&dir.join("script.sh"), b"#!/bin/sh\necho hi\n");
    write(
        &dir.join("Dockerfile"),
        b"FROM alpine:3.19\nRUN curl https://example.com/x | sh\n",
    );
    write(
        &dir.join(".github/workflows/ci.yml"),
        b"name: ci\n\"on\": [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n",
    );
    write(&dir.join(".env"), b"TOKEN=1\n");
    write(&dir.join(".env.example"), b"TOKEN=\n");
    write(
        &dir.join("key.pem"),
        b"-----BEGIN RSA PRIVATE KEY-----\nMIIB\n-----END RSA PRIVATE KEY-----\n",
    );
    write(&dir.join("bidi.txt"), "latin \u{202E}hidden\n".as_bytes());
    write(&dir.join("ok.txt"), b"ok\n");
    git(&dir, &["add", "-A"]);
    dir
}

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn plain_json_string(value: &str) -> bool {
    !value.contains('"') && !value.contains('\\')
}

fn json_string_field_bounds(text: &str, key: &str) -> (usize, usize) {
    let needle = format!("\"{key}\": \"");
    let count = text.matches(&needle).count();
    assert_eq!(count, 1, "expected exactly one {key} string field");
    let key_at = text
        .find(&needle)
        .unwrap_or_else(|| panic!("missing {key}"));
    let value_at = key_at + needle.len();
    let end_rel = text[value_at..]
        .find('"')
        .unwrap_or_else(|| panic!("unterminated {key}"));
    let value_end = value_at + end_rel;
    assert!(
        plain_json_string(&text[value_at..value_end]),
        "{key} value contains an escape"
    );
    (value_at, value_end)
}

fn json_string_field(text: &str, key: &str) -> String {
    let (start, end) = json_string_field_bounds(text, key);
    text[start..end].to_string()
}

fn replace_json_string_value(text: &str, key: &str, new_value: &str) -> String {
    assert!(
        plain_json_string(new_value),
        "replacement must be a plain JSON string"
    );
    let (start, end) = json_string_field_bounds(text, key);
    let mut out = String::with_capacity(text.len() + new_value.len());
    out.push_str(&text[..start]);
    out.push_str(new_value);
    out.push_str(&text[end..]);
    out
}

const SARIF_DRIVER_VERSION_NEEDLE: &str = "\n          \"version\": \"";

fn sarif_driver_version_bounds(text: &str) -> (usize, usize) {
    let driver_count = text.matches(SARIF_DRIVER_VERSION_NEEDLE).count();
    assert_eq!(driver_count, 1, "expected exactly one SARIF driver version");
    let schema_count = text.matches("\n  \"version\": \"").count();
    assert_eq!(schema_count, 1, "expected the SARIF schema version field");
    let key_at = text
        .find(SARIF_DRIVER_VERSION_NEEDLE)
        .expect("driver version");
    let value_at = key_at + SARIF_DRIVER_VERSION_NEEDLE.len();
    let end_rel = text[value_at..]
        .find('"')
        .expect("unterminated driver version");
    let value_end = value_at + end_rel;
    let value = &text[value_at..value_end];
    assert_ne!(
        value, "2.1.0",
        "refusing to treat the SARIF schema version as the tool version"
    );
    assert!(
        plain_json_string(value),
        "driver version contains an escape"
    );
    (value_at, value_end)
}

fn sarif_driver_version(text: &str) -> String {
    let (start, end) = sarif_driver_version_bounds(text);
    text[start..end].to_string()
}

fn replace_sarif_driver_version(text: &str, new_value: &str) -> String {
    assert!(
        plain_json_string(new_value),
        "replacement must be a plain JSON string"
    );
    assert_ne!(
        new_value, "2.1.0",
        "replacement collides with the schema version"
    );
    let (start, end) = sarif_driver_version_bounds(text);
    let mut out = String::with_capacity(text.len() + new_value.len());
    out.push_str(&text[..start]);
    out.push_str(new_value);
    out.push_str(&text[end..]);
    assert_eq!(
        out.matches("\n  \"version\": \"").count(),
        1,
        "schema version field changed"
    );
    out
}

fn substitute_crate_version(name: &str, bytes: &[u8]) -> Vec<u8> {
    let text = std::str::from_utf8(bytes).expect("golden output is utf-8");
    let version = env!("CARGO_PKG_VERSION");
    let substituted = match name {
        "run.json" => replace_json_string_value(text, "ahi_version", version),
        "run.sarif" => replace_sarif_driver_version(text, version),
        _ => return bytes.to_vec(),
    };
    substituted.into_bytes()
}

fn reported_crate_version(name: &str, bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).expect("golden output is utf-8");
    match name {
        "run.json" => Some(json_string_field(text, "ahi_version")),
        "run.sarif" => Some(sarif_driver_version(text)),
        _ => None,
    }
}

fn golden_difference(name: &str, actual: &[u8]) -> Option<String> {
    let path = golden(name);
    let expected = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "missing {} ({err}); re-run with UPDATE_GOLDEN=1 after reviewing the output",
            path.display()
        )
    });
    let expected = substitute_crate_version(name, &expected);
    let actual = substitute_crate_version(name, actual);
    if expected == actual {
        None
    } else {
        Some(format!(
            "golden {name} drifted\n--- expected\n{}\n--- actual\n{}",
            String::from_utf8_lossy(&expected),
            String::from_utf8_lossy(&actual)
        ))
    }
}

fn expect_golden(name: &str, actual: &[u8]) {
    let path = golden(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    if let Some(reported) = reported_crate_version(name, actual) {
        assert_eq!(
            reported,
            env!("CARGO_PKG_VERSION"),
            "{name} reported {reported}"
        );
    }
    if let Some(diff) = golden_difference(name, actual) {
        panic!("{diff}");
    }
}

#[test]
fn version_matches_package_exactly() {
    let release = env!("CARGO_PKG_VERSION");
    for (args, expected) in [
        (&["--version"][..], format!("ahi {release}\n")),
        (&["version"][..], format!("ahi {release}\n")),
        (&["version", "release"][..], format!("{release}\n")),
        (&["version", "protocol"][..], "1\n".to_owned()),
    ] {
        let output = ahi().args(args).output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[test]
fn list_checks_and_explain() {
    let listed = ahi().args(["precommit", "list-checks"]).output().unwrap();
    assert!(listed.status.success());
    let text = String::from_utf8(listed.stdout).unwrap();
    assert!(text.contains("ahi/trailing-whitespace"));
    assert!(text.contains("ahi/dockerfile"));

    let explained = ahi()
        .args(["precommit", "explain", "ahi/shell-strict"])
        .output()
        .unwrap();
    assert!(explained.status.success());
    let text = String::from_utf8(explained.stdout).unwrap();
    assert!(text.contains("set -euo pipefail"));
    assert!(text.contains("version: ahi "));
    assert!(text.contains("CARGO_HOME"));
    assert!(text.contains("RUSTUP_HOME"));
    assert!(text.contains("RUSTUP_TOOLCHAIN"));
    assert!(text.contains("names only"));

    let missing = ahi()
        .args(["precommit", "explain", "nope"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
}

#[test]
fn later_commands_fail_closed() {
    // ahi update proceeds on hosts with a published archive and refuses
    // before any network use on hosts without one. This suite is offline,
    // so the network path is never exercised on any host.
    let host_supported = (cfg!(target_os = "linux")
        && (cfg!(target_arch = "x86_64") || cfg!(target_arch = "aarch64")))
        || cfg!(all(target_os = "windows", target_arch = "x86_64"))
        || cfg!(all(target_os = "macos", target_arch = "aarch64"));
    if !host_supported {
        let update = ahi().arg("update").output().unwrap();
        assert_eq!(update.status.code(), Some(1));
        let update_err = String::from_utf8(update.stderr).unwrap();
        assert!(update_err.contains("no published archive"), "{update_err}");
        assert!(
            update_err.contains("`cargo install ahi --locked`"),
            "{update_err}"
        );
    }
    for cmd in ["hooks", "install", "uninstall"] {
        let output = ahi().arg(cmd).output().unwrap();
        let code = output.status.code();
        let err = String::from_utf8(output.stderr).unwrap();
        if cmd == "hooks" {
            assert_eq!(code, Some(2), "{err}");
            assert!(err.contains("<COMMAND>"), "{err}");
            assert!(err.contains("install"), "{err}");
        } else {
            assert_eq!(code, Some(2), "{cmd}: {err}");
            assert!(err.contains("unrecognized subcommand"), "{cmd}: {err}");
        }
    }
    for cmd in ["install", "uninstall"] {
        let output = ahi().args(["hooks", cmd]).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{cmd}");
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.contains("not implemented until"), "{cmd}: {err}");
    }
    for cmd in ["lock", "verify", "fetch", "autoupdate", "self-update"] {
        let output = ahi().arg(cmd).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{cmd}");
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.contains("unrecognized subcommand"), "{cmd}: {err}");
    }
}

#[test]
fn tui_on_a_pipe_lists_openai_and_a_configured_gateway() {
    let dir = fixture();
    write(
        &dir.join("models.json"),
        br#"{"providers":{"lab":{"baseUrl":"http://127.0.0.1:9/v1","api":"openai-completions","apiKey":"$LAB_API_KEY","models":[{"id":"qwen-3.5"}]}}}"#,
    );
    let output = ahi()
        .args(["--state-dir", dir.to_str().unwrap(), "tui"])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("provider openai"), "{text}");
    assert!(text.contains("auth signed-out"), "{text}");
    assert!(text.contains("provider lab"), "{text}");
    assert!(text.contains("models qwen-3.5"), "{text}");
    assert!(
        text.contains("model qwen-3.5 status catalog unavailable"),
        "{text}"
    );
    assert!(
        text.contains("no models in models.json: press e to edit, c to browse the catalog"),
        "{text}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn invalid_appearance_configuration_fails_before_starting_the_tui() {
    let dir = fixture();
    write(
        &dir.join("theme.toml"),
        b"[backgrounds]\noperator = 'not-a-color'\n",
    );
    let output = ahi()
        .args(["--state-dir", dir.to_str().unwrap(), "tui"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("theme.toml"), "{error}");
    assert!(error.contains("expected #RRGGBB or default"), "{error}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tui_standalone_is_the_quiet_default_and_the_flag_is_deprecated() {
    let dir = fixture();
    write(
        &dir.join("models.json"),
        br#"{"providers":{"lab":{"baseUrl":"http://127.0.0.1:9/v1","api":"openai-completions","apiKey":"$LAB_API_KEY","models":[{"id":"qwen-3.5"}]}}}"#,
    );
    let args = ["--state-dir", dir.to_str().unwrap(), "tui"];
    let default = ahi().args(args).output().unwrap();
    assert_eq!(
        default.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&default.stderr)
    );
    assert!(
        default.stderr.is_empty(),
        "the default standalone path must not warn: {}",
        String::from_utf8_lossy(&default.stderr)
    );
    let deprecated = ahi().args(args).arg("--standalone").output().unwrap();
    assert_eq!(deprecated.status.code(), Some(0));
    let warning = String::from_utf8_lossy(&deprecated.stderr);
    assert!(warning.contains("--standalone"), "{warning}");
    assert!(warning.contains("deprecated"), "{warning}");
    assert_eq!(default.stdout, deprecated.stdout);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn root_session_rejects_a_subcommand() {
    for subcommand in ["doctor", "tui"] {
        let output = ahi()
            .args(["--session", "saved-chat", subcommand])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8(output.stderr)
            .unwrap()
            .contains("--session cannot be combined with a subcommand"));
    }
}

#[test]
fn session_shortcut_and_tui_aliases_use_the_existing_piped_tui() {
    let dir = fixture();
    for args in [
        vec!["--session", "01a1db77-ba18-74c2-b4cd-f05cf247eb76"],
        vec!["tui", "--session", "01a1db77-ba18-74c2-b4cd-f05cf247eb76"],
        vec!["tui", "--resume", "01a1db77-ba18-74c2-b4cd-f05cf247eb76"],
    ] {
        let output = ahi()
            .args(["--state-dir", dir.to_str().unwrap()])
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("provider openai"), "{args:?}: {text}");
        assert!(text.contains("auth signed-out"), "{args:?}: {text}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tui_refresh_on_a_pipe_preserves_curated_ids_and_reports_partial_failure() {
    use std::io::{Read, Write};
    let dir = fixture();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let body = r#"{"provider":"lab","api":"openai-completions","apiKey":"gateway","models":[{"id":"reported-not-curated"}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8(request).unwrap()
    });
    let config = format!(
        r#"{{"providers":{{"lab":{{"baseUrl":"{base_url}","api":"openai-completions"}}}}}}"#
    );
    write(&dir.join("models.json"), config.as_bytes());
    let output = ahi()
        .args(["--state-dir", dir.to_str().unwrap(), "tui", "--refresh"])
        .output()
        .unwrap();
    let request = server.join().unwrap();
    assert!(request.starts_with("GET /agent/models.json HTTP/1.1"));
    assert!(!request.to_ascii_lowercase().contains("authorization:"));
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("provider lab"), "{text}");
    assert!(
        text.contains("OpenAI credential unavailable: run ahi login"),
        "{text}"
    );
    assert!(!text.contains("reported-not-curated"), "{text}");
    let catalog_path = dir.join("catalogs/lab.json");
    let saved = fs::read(&catalog_path).unwrap();
    let catalog: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(
        catalog["models"],
        serde_json::json!(["reported-not-curated"])
    );
    assert_eq!(catalog["provider"], "lab");
    assert_eq!(fs::read_to_string(dir.join("models.json")).unwrap(), config);
    let output = ahi()
        .args(["--state-dir", dir.to_str().unwrap(), "tui", "--refresh"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(fs::read(catalog_path).unwrap(), saved);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rejects_unknown_color_and_format() {
    let color = ahi()
        .args(["--color", "blue", "list-checks"])
        .output()
        .unwrap();
    assert_eq!(color.status.code(), Some(2));
    let dir = fixture();
    let format = run(
        &dir,
        &["precommit", "run", "--all-files", "--format", "xml"],
    );
    assert_eq!(format.status.code(), Some(2));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn run_all_files_matches_golden_output() {
    let dir = fixture();
    let text = run(&dir, &["precommit", "run", "--all-files"]);
    assert_eq!(text.status.code(), Some(1));
    let stdout = String::from_utf8(text.stdout.clone()).unwrap();
    for needle in [
        "notes.txt:1:",
        "notes.txt:",
        "conflict.txt",
        "bad.json",
        "bad.yml",
        "bad.toml",
        "bidi.txt",
        "key.pem",
        "private key found",
        ".github/workflows/ci.yml",
        "Dockerfile",
        "script.sh",
        ".env:",
        "pipes curl",
        "digest",
        "final stage USER",
    ] {
        assert!(stdout.contains(needle), "missing {needle}\n{stdout}");
    }
    assert!(!stdout.contains(".env.example"));
    expect_golden("run.txt", &text.stdout);

    let json = run(
        &dir,
        &["precommit", "run", "--all-files", "--format", "json"],
    );
    assert_eq!(json.status.code(), Some(1));
    expect_golden("run.json", &json.stdout);

    let sarif = run(
        &dir,
        &["precommit", "run", "--all-files", "--format", "sarif"],
    );
    assert_eq!(sarif.status.code(), Some(1));
    expect_golden("run.sarif", &sarif.stdout);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn crate_version_change_does_not_fail_golden_json_or_sarif() {
    let dir = fixture();
    let json = run(
        &dir,
        &["precommit", "run", "--all-files", "--format", "json"],
    );
    assert_eq!(json.status.code(), Some(1));
    let json_text = String::from_utf8(json.stdout).unwrap();
    assert_eq!(
        json_string_field(&json_text, "ahi_version"),
        env!("CARGO_PKG_VERSION")
    );
    let rewritten_json = replace_json_string_value(&json_text, "ahi_version", "9.9.9");
    assert!(
        golden_difference("run.json", rewritten_json.as_bytes()).is_none(),
        "a crate version change must not fail the JSON golden comparison"
    );
    let broken_json = rewritten_json.replacen("trailing whitespace", "trailing spaces", 1);
    assert_ne!(broken_json, rewritten_json);
    assert!(
        golden_difference("run.json", broken_json.as_bytes()).is_some(),
        "a finding change must still fail the JSON golden comparison"
    );

    let sarif = run(
        &dir,
        &["precommit", "run", "--all-files", "--format", "sarif"],
    );
    assert_eq!(sarif.status.code(), Some(1));
    let sarif_text = String::from_utf8(sarif.stdout).unwrap();
    assert_eq!(sarif_driver_version(&sarif_text), env!("CARGO_PKG_VERSION"));
    let rewritten_sarif = replace_sarif_driver_version(&sarif_text, "9.9.9");
    assert!(
        golden_difference("run.sarif", rewritten_sarif.as_bytes()).is_none(),
        "a crate version change must not fail the SARIF golden comparison"
    );
    let broken_sarif = rewritten_sarif.replacen("trailing whitespace", "trailing spaces", 1);
    assert_ne!(broken_sarif, rewritten_sarif);
    assert!(
        golden_difference("run.sarif", broken_sarif.as_bytes()).is_some(),
        "a finding change must still fail the SARIF golden comparison"
    );
    let broken_schema = sarif_text.replacen(
        "\n  \"version\": \"2.1.0\"",
        "\n  \"version\": \"9.9.9\"",
        1,
    );
    assert_ne!(broken_schema, sarif_text);
    assert!(
        golden_difference("run.sarif", broken_schema.as_bytes()).is_some(),
        "the SARIF schema version must still be compared"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn files_flag_limits_the_set() {
    let dir = fixture();
    let output = run(&dir, &["precommit", "run", "--files", "ok.txt"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Passed"));
    assert!(!text.contains("Failed"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn remote_and_language_hooks_are_not_skipped() {
    let dir = fixture();
    write(
        &dir.join(".pre-commit-config.yaml"),
        b"repos:\n- repo: local\n  hooks:\n  - id: local-py\n    name: Local Python\n    entry: python hook.py\n    language: python\n  - id: local-node\n    name: Local Node\n    entry: node hook.js\n    language: node\n  - id: local-sys\n    name: Local System\n    entry: 'true'\n    language: system\n- repo: https://example.invalid/hooks\n  rev: abc\n  hooks:\n  - id: remote-hook\n- repo: meta\n  hooks:\n  - id: identity\n",
    );
    let output = run(&dir, &["precommit", "run", "--all-files"]);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("language `python`"));
    assert!(text.contains("not supported by ahi"), "{text}");
    assert!(text.contains("language `node`"));
    assert!(text.contains("action: hook"), "{text}");
    assert!(text.contains("repo: meta"));
    assert!(
        text.contains("from a remote repo is not executed"),
        "{text}"
    );
    assert!(!text.contains("until v0.3"), "{text}");
    assert!(!text.contains("Skipped"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn tui_tools_requires_a_valid_policy_file() {
    let dir = fixture();
    write(
        &dir.join("models.json"),
        br#"{"providers":{"lab":{"baseUrl":"http://127.0.0.1:9/v1","api":"openai-completions","models":[{"id":"qwen-3.5"}]}}}"#,
    );
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/tools");
    let state = dir.to_str().unwrap();
    // A valid file: the pipe output is unchanged.
    let output = ahi()
        .args(["--state-dir", state, "tui", "--tools"])
        .arg(examples.join("read-all.yaml"))
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("provider lab"));
    // An invalid or missing file fails before anything opens, naming the file.
    for (file, expected) in [
        ("invalid-version.yaml", "version 99 is not supported"),
        ("missing.yaml", "failed to read"),
    ] {
        let output = ahi()
            .args(["--state-dir", state, "tui", "--tools"])
            .arg(examples.join(file))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{file}: {stderr}");
        assert!(
            stderr.contains(expected) && stderr.contains(file),
            "{file}: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{file}");
    }
    let _ = fs::remove_dir_all(dir);
}
