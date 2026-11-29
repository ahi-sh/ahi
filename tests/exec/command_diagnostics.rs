use super::*;
use serde_json::{json, Value};

#[test]
#[ignore = "requires uv with pytest, Cargo, Make, Clang, Icarus Verilog and Yosys"]
fn selected_commands_report_project_failures() {
    let python = std::env::var("AHI_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let cases = [
        (
            "script",
            vec![
                "uv",
                "run",
                "--offline",
                "--no-project",
                "--python",
                &python,
                "load_input.py",
            ],
        ),
        (
            "pytest",
            vec![
                "uv",
                "run",
                "--offline",
                "--no-project",
                "--python",
                &python,
                "-m",
                "pytest",
                "-q",
                "--tb=short",
                "--color=no",
                "test_range.py",
            ],
        ),
        (
            "check",
            vec![
                "cargo",
                "check",
                "--offline",
                "--features",
                "overlap",
                "--message-format=json",
            ],
        ),
        ("test", vec!["cargo", "test", "--offline", "--lib"]),
        ("compile", vec!["make", "compile"]),
        ("link", vec!["make", "link"]),
        ("project-test", vec!["make", "verify"]),
        (
            "elaborate",
            vec!["iverilog", "-g2012", "-s", "Top", "missing.sv"],
        ),
        ("simulate", vec!["vvp", "simulation"]),
        (
            "synthesize",
            vec![
                "yosys",
                "-Q",
                "-T",
                "-p",
                "read_verilog missing.sv; hierarchy -check -top Top",
            ],
        ),
    ];
    let calls: Vec<_> = cases
        .iter()
        .map(|(id, argv)| {
            (
                *id,
                "run_command",
                json!({"argv":argv,"diagnostics":{"target":id}}),
            )
        })
        .collect();
    let (url, gateway) = loopback(tool_round(&calls, "done"));
    let dir = fixture(&url);
    let work = dir.join("work").canonicalize().unwrap();
    let files = [
        ("load_input.py", "def load():\n    raise ValueError('missing input')\nload()\n"),
        ("test_range.py", "def test_limit():\n    assert 2 < 1\n"),
        ("Cargo.toml", "[package]\nname='controller'\nversion='0.1.0'\nedition='2021'\n[features]\noverlap=[]\n"),
        ("src/lib.rs", "#[cfg(feature=\"overlap\")]\nfn inspect(items: &mut Vec<usize>) {\n    let first = &mut *items;\n    let second = &mut *items;\n    first.push(second.len());\n}\n#[test]\nfn test_pressure() { panic!(\"lost pressure\"); }\n"),
        ("bad.cpp", "int limit() {\n    return missing_limit;\n}\n"),
        ("startup.c", "int read_voltage(void);\nint main(void) { return read_voltage(); }\n"),
        ("driver.cpp", "int available() { return 1; }\n"),
        ("checks.cpp", "#include <cassert>\nint main() { assert(2 < 1); }\n"),
        ("Makefile", "compile:\n\tclang++ -fsyntax-only bad.cpp\nlink:\n\tclang -c startup.c -o startup.o\n\tclang++ -c driver.cpp -o driver.o\n\tclang++ startup.o driver.o -o control\nverify:\n\tclang++ checks.cpp -o checks\n\t./checks\n"),
        ("missing.sv", "module Top;\n    Missing engine();\nendmodule\n"),
        ("bench.sv", "module Top;\n    initial begin : monitor\n        #11 $fatal(1, \"missing clock\");\n    end\nendmodule\n"),
    ];
    for (name, text) in files {
        fs::write(work.join(name), text).unwrap();
    }
    let output = Command::new("iverilog")
        .current_dir(&work)
        .args(["-g2012", "-s", "Top", "-o", "simulation", "bench.sv"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", err(&output));
    let rules: Vec<_> = cases.iter().map(|(id,argv)| json!({"id":id,"action":"command","match":{"argv":argv},"effect":"approve"})).collect();
    let policy = dir.join("ops/diagnostics.yaml");
    fs::write(&policy, json!({"version":1,"rules":rules}).to_string()).unwrap();
    let result = exec(
        &dir,
        &[
            "-p",
            "report the failures",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&result), 0, "{}", err(&result));
    let requests = gateway.join().unwrap();
    let body: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    for (id, argv) in cases {
        let message = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == id)
            .unwrap();
        let raw = message["content"].as_str().unwrap();
        let report: Value = serde_json::from_str(raw).unwrap_or_else(|_| panic!("{id}: {raw}"));
        let findings = report["diagnostics"].as_array().unwrap();
        assert!(
            report["exit_code"].as_i64().is_some_and(|exit| exit != 0),
            "{id}: {report}"
        );
        assert!(report["execution_host"]
            .as_str()
            .is_some_and(|name| !name.is_empty()));
        assert_eq!(report["cwd"], json!(work));
        assert_eq!(report["selected_target"], id);
        assert_eq!(report["commands"][0]["argv"], json!(argv));
        assert!(
            !findings.is_empty() && findings.iter().all(|d| d["command"] == 0),
            "{id}: {report}"
        );
        let location = |d: &Value, file: &str, line: u64| {
            d["primary"]["path"]
                .as_str()
                .is_some_and(|p| Path::new(p).ends_with(file))
                && d["primary"]["line"] == line
        };
        let text = findings
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let matched = match id {
            "script" => findings.iter().any(|d| {
                location(d, "load_input.py", 2)
                    && d["related"].as_array().is_some_and(|a| a.len() == 2)
            }),
            "pytest" => findings.iter().any(|d| {
                location(d, "test_range.py", 2) && d["test"] == "test_range.py::test_limit"
            }),
            "check" => findings.iter().any(|d| {
                d["code"] == "E0499"
                    && location(d, "src/lib.rs", 4)
                    && d["related"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|span| span["line"] == 3))
            }),
            "test" => {
                findings
                    .iter()
                    .any(|d| location(d, "src/lib.rs", 8) && d["test"] == "test_pressure")
                    && text.contains("lost pressure")
            }
            "compile" => findings.iter().any(|d| {
                location(d, "bad.cpp", 2)
                    && d["possible_emitter"].as_u64().is_some_and(|i| {
                        report["commands"][i as usize]["argv"]
                            == json!(["clang++", "-fsyntax-only", "bad.cpp"])
                    })
            }),
            "link" => {
                text.contains("read_voltage")
                    && report["commands"].as_array().unwrap().iter().any(|c| {
                        c["argv"] == json!(["clang++", "startup.o", "driver.o", "-o", "control"])
                    })
            }
            "project-test" => findings.iter().any(|d| location(d, "checks.cpp", 2)),
            "elaborate" => findings.iter().any(|d| {
                location(d, "missing.sv", 2) && d["message"].to_string().contains("Missing")
            }),
            "simulate" => {
                findings.iter().any(|d| location(d, "bench.sv", 3))
                    && text.contains("Top.monitor")
                    && text.contains("11")
            }
            "synthesize" => text.contains("engine") && text.contains("Missing"),
            _ => unreachable!(),
        };
        assert!(matched, "{id}: {report}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn abbreviated_command_recovers_with_the_same_invocation() {
    use std::os::unix::fs::PermissionsExt;
    let sensitive = "fixture-credential";
    let argv = ["sh", "validate.sh", "--token", sensitive];
    let case = [(
        "validation",
        "run_command",
        json!({"argv":argv,"diagnostics":{}}),
    )];
    let mut replies = Vec::new();
    for _ in 0..3 {
        replies.extend(tool_round(&case, "complete"));
    }
    let (url, gateway) = loopback(replies);
    let dir = fixture(&url);
    let work = dir.join("work");
    fs::write(
        work.join("validate.sh"),
        r#"if [ "$(cat limits.cfg)" = ready ]; then exit 0; fi
awk 'BEGIN {for (i=0;i<4000;i++) print "checking the input range"}' >&2
printf 'limits.cfg:1: error: value out of range (%s)\n' "$2" >&2
exit 7
"#,
    )
    .unwrap();
    fs::write(work.join("limits.cfg"), "invalid\n").unwrap();
    let policy = dir.join("ops/check.yaml");
    fs::write(&policy,"version: 1\nrules:\n  - {id: check, action: command, match: {argv: [sh, validate.sh]}, effect: approve}\n").unwrap();
    for attempt in 0..3 {
        if attempt == 2 {
            fs::write(work.join("limits.cfg"), "ready\n").unwrap();
        }
        let output = ahi(&dir)
            .env(
                "AHI_COMMAND_DIAGNOSTIC_LOGS",
                if attempt == 1 { "1" } else { "0" },
            )
            .args([
                "exec",
                "--standalone",
                "--model",
                "local/vendor/model",
                "--tools",
                policy.to_str().unwrap(),
                "-p",
                "validate input",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", err(&output));
    }
    for (attempt, raw) in gateway
        .join()
        .unwrap()
        .iter()
        .skip(1)
        .step_by(2)
        .enumerate()
    {
        let body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        let content = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let report: Value = serde_json::from_str(content).unwrap();
        assert!(!content.contains(sensitive), "{report}");
        let items = report["diagnostics"].as_array().unwrap();
        if attempt == 2 {
            assert_eq!(report["exit_code"], 0);
            assert!(items.is_empty());
            continue;
        }
        assert_eq!(report["exit_code"], 7, "{report}");
        assert!(
            items
                .iter()
                .any(|d| d["primary"]["path"] == "limits.cfg" && d["primary"]["line"] == 1),
            "{report}"
        );
        if attempt == 0 {
            assert_eq!(report["abbreviated"], true);
            assert!(report["raw_output"].is_null());
        } else {
            let path = Path::new(report["raw_output"]["stderr"].as_str().unwrap());
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
            assert!(fs::read_to_string(path)
                .unwrap()
                .ends_with(&format!("value out of range ({sensitive})\n")));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
