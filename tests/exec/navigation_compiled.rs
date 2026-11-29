use super::*;
use serde_json::{json, Value};

fn inspect(dir: &Path, calls: &[(&str, &str, Value)]) -> Value {
    let (url, gateway) = loopback(tool_round(calls, "done"));
    let registry = dir.join("state/models.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    settings["providers"]["local"]["baseUrl"] = json!(url);
    fs::write(registry, settings.to_string()).unwrap();
    let policy = dir.join("ops/analysis.yaml");
    fs::write(&policy,"version: 2\ndefault_mode: read\nmodes:\n  read:\n    allow:\n      files:\n        - {tools: [inspect_source, read_file], paths: [src]}\n").unwrap();
    let run = exec(
        dir,
        &[
            "-p",
            "inspect the selected targets",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&run), 0, "{}", err(&run));
    let requests = gateway.join().unwrap();
    let body: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    body["messages"].clone()
}

fn content<'a>(messages: &'a Value, id: &str) -> &'a str {
    messages
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["tool_call_id"] == id)
        .unwrap()["content"]
        .as_str()
        .unwrap()
}

fn result(messages: &Value, id: &str) -> Value {
    let text = content(messages, id);
    serde_json::from_str(text).unwrap_or_else(|_| panic!("{id}: {text}"))
}

fn verify_page(dir: &Path, outline: &Value, name: &str, parent: &str, expected: &str) {
    let row = outline["declarations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == name)
        .unwrap();
    assert_eq!(row["parent"], parent);
    let start = row["start_line"].as_u64().unwrap();
    let lines = row["end_line"].as_u64().unwrap() - start + 1;
    assert_eq!(lines, expected.lines().count() as u64);
    let page = inspect(
        dir,
        &[(
            "page",
            "read_file",
            json!({"path":row["path"],"offset":start,"limit":lines}),
        )],
    );
    let actual = content(&page, "page");
    for line in expected.lines() {
        assert!(actual.contains(line), "{actual}");
    }
}

#[test]
fn cargo_binary_selection_and_standalone_rust_outline() {
    let dir = fixture("http://127.0.0.1");
    let src = dir.join("work/src");
    fs::write(src.join("Cargo.toml"),"[package]\nname='control'\nversion='1.0.0'\nedition='2021'\n[[bin]]\nname='host'\npath='host.rs'\n[[bin]]\nname='device'\npath='device.rs'\n").unwrap();
    for target in ["host", "device"] {
        fs::write(
            src.join(format!("{target}.rs")),
            format!("mod {target}_driver;\nfn main() {{\n    {target}_driver::initialize();\n}}\n"),
        )
        .unwrap();
        fs::write(
            src.join(format!("{target}_driver.rs")),
            "\npub fn initialize() {}\n",
        )
        .unwrap();
    }
    fs::write(src.join("outline.rs"),"mod control {\n    struct Valve;\n    impl Valve {\n        fn position(&self) -> i32 {\n            17\n        }\n    }\n}\n").unwrap();
    let trace = |target| json!({"operation":"trace_entry_point","path":"src","language":"rust","argv":["cargo","run","--bin",target]});
    let messages = inspect(
        &dir,
        &[
            (
                "outline",
                "inspect_source",
                json!({"language":"rust","operation":"outline","path":"src","source":"outline.rs"}),
            ),
            ("host", "inspect_source", trace("host")),
            ("device", "inspect_source", trace("device")),
        ],
    );
    for (target, manifest_line) in [("host", 6), ("device", 9)] {
        let report = result(&messages, target);
        assert_eq!(report["unresolved"], json!([]), "{report}");
        let steps = report["steps"].as_array().unwrap();
        assert_eq!(steps[0]["line"], manifest_line);
        assert_eq!(steps[0]["path"], "src/Cargo.toml");
        assert_eq!(steps[2]["path"], format!("src/{target}.rs"));
        assert_eq!(steps[2]["line"], 2);
        assert_eq!(steps[3]["line"], 3);
        assert_eq!(steps[4]["line"], 1);
        assert_eq!(steps[5]["path"], format!("src/{target}_driver.rs"));
        assert_eq!(steps[5]["line"], 2);
    }
    verify_page(
        &dir,
        &result(&messages, "outline"),
        "position",
        "control::impl Valve",
        "fn position(&self) -> i32 {\n            17\n        }",
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires Clang AST support"]
fn clang_target_membership_embedded_entry_and_standalone_outline() {
    let dir = fixture("http://127.0.0.1");
    let src = dir.join("work/src").canonicalize().unwrap();
    fs::write(src.join("outline.cpp"),"namespace control {\nstruct Valve {\n    int position() {\n        return 17;\n    }\n    int current();\n};\n}\nint control::Valve::current(){return 3;}\n").unwrap();
    fs::write(src.join("host.c"), "int main(void) { return 1; }\n").unwrap();
    fs::write(src.join("other.c"), "\nint main(void) { return 2; }\n").unwrap();
    fs::write(
        src.join("startup.c"),
        "void decoy(void) {}\nvoid Reset_Handler(void) {}\n",
    )
    .unwrap();
    fs::write(src.join("common.c"), "int version(void) {return 17;}\n").unwrap();
    fs::write(
        src.join("system.c"),
        "#include <stdio.h>\nint main(void){return 0;}\n",
    )
    .unwrap();
    let build = |argv: &[&str]| {
        let result = Command::new("clang")
            .args(argv)
            .current_dir(&src)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", err(&result));
    };
    for (name, obj) in [
        ("host.c", "host.o"),
        ("other.c", "other.o"),
        ("common.c", "common.o"),
    ] {
        build(&["-c", name, "-o", obj]);
    }
    build(&["host.o", "common.o", "-o", "host-linked"]);
    build(&["other.o", "common.o", "-o", "other-linked"]);
    let mut records = json!([
        {"directory":src,"file":"host.c","arguments":["clang","host.c","-o","host"]},
        {"directory":src,"file":"other.c","arguments":["clang","other.c","-o","other"]},
        {"directory":src,"file":"startup.c","arguments":["clang","--target=arm-none-eabi","-c","startup.c","-o","startup.o"]},
        {"directory":src,"file":"host.c","arguments":["clang","-c","host.c","-o","host.o"]},
        {"directory":src,"file":"other.c","arguments":["clang","-c","other.c","-o","other.o"]},
        {"directory":src,"file":"common.c","arguments":["clang","-c","common.c","-o","common.o"]}
    ]);
    let mut large_link = vec!["clang".to_owned(), "host.o".into()];
    for index in 0..16 {
        let source = format!("unit{index}.c");
        let object = format!("unit{index}.o");
        fs::write(
            src.join(&source),
            format!("int symbol{index}(void) {{return {index};}}\n"),
        )
        .unwrap();
        records.as_array_mut().unwrap().push(
            json!({"directory":src,"file":source,"arguments":["clang","-c",source,"-o",object]}),
        );
        large_link.push(object);
    }
    large_link.extend(["-o".into(), "application".into()]);
    fs::write(src.join("compile_commands.json"), records.to_string()).unwrap();
    let trace = |target| json!({"operation":"trace_entry_point","path":"src","language":"c","select":target});
    let embedded = |input| json!({"operation":"trace_entry_point","path":"src","language":"c","select":"device.elf","argv":["ld","-e","Reset_Handler",input,"-o","device.elf"]});
    let linked = |input, other, output| json!({"operation":"trace_entry_point","path":"src","language":"c","select":output,"argv":["clang",input,other,"-o",output]});
    let messages = inspect(
        &dir,
        &[
            (
                "host-linked",
                "inspect_source",
                linked("host.o", "common.o", "host-linked"),
            ),
            (
                "other-linked",
                "inspect_source",
                linked("other.o", "common.o", "other-linked"),
            ),
            (
                "ambiguous",
                "inspect_source",
                linked("other.o", "host.o", "invalid"),
            ),
            (
                "system",
                "inspect_source",
                json!({"language":"c","operation":"outline","path":"src","source":"system.c"}),
            ),
            (
                "outline",
                "inspect_source",
                json!({"language":"cpp","operation":"outline","path":"src","source":"outline.cpp"}),
            ),
            ("host", "inspect_source", trace("host")),
            ("other", "inspect_source", trace("other")),
            ("device", "inspect_source", embedded("startup.o")),
            ("mismatch", "inspect_source", embedded("unrelated.o")),
            ("object", "inspect_source", trace("startup.o")),
        ],
    );
    for (target, file, line, name) in [
        ("host", "host.c", 1, "main"),
        ("other", "other.c", 2, "main"),
        ("device", "startup.c", 2, "Reset_Handler"),
        ("host-linked", "host.c", 1, "main"),
        ("other-linked", "other.c", 2, "main"),
    ] {
        let report = result(&messages, target);
        assert_eq!(report["unresolved"], json!([]), "{report}");
        let steps = report["steps"].as_array().unwrap();
        assert_eq!(steps[0]["path"], "src/compile_commands.json");
        let definition = steps.last().unwrap();
        assert_eq!(definition["path"], format!("src/{file}"));
        assert_eq!(definition["line"], line);
        assert_eq!(definition["name"], name);
    }
    assert!(content(&messages, "system").contains("required headers inside the authorized scope"));
    assert_eq!(
        result(&messages, "ambiguous")["candidates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for id in ["object", "mismatch", "ambiguous"] {
        assert!(!result(&messages, id)["unresolved"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    let cpp = result(&messages, "outline");
    let external = cpp["declarations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "current" && row["start_line"] == 9)
        .unwrap();
    assert_eq!(external["parent"], "control::Valve");
    let full =
        json!({"operation":"trace_entry_point","path":"src","language":"c","argv":large_link});
    let mut narrowed = full.clone();
    narrowed["source"] = json!("host.c");
    let large = inspect(
        &dir,
        &[
            ("all", "inspect_source", full),
            ("selected", "inspect_source", narrowed),
        ],
    );
    for (id, count) in [("all", 17), ("selected", 1)] {
        let report = result(&large, id);
        assert_eq!(report["unresolved"], json!([]), "{report}");
        assert_eq!(report["examined_units"], count);
        assert_eq!(
            report["steps"].as_array().unwrap().last().unwrap()["path"],
            "src/host.c"
        );
    }
    verify_page(
        &dir,
        &result(&messages, "outline"),
        "position",
        "control::Valve",
        "int position() {\n        return 17;\n    }",
    );
    fs::remove_dir_all(dir).unwrap();
}
