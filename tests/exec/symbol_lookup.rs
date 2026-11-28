use super::*;

#[test]
#[ignore = "requires rust-analyzer with LSIF support on the operator PATH"]
fn rust_symbol_lookup_follows_the_enabled_import_alias() {
    use serde_json::json;
    let reference = json!({
        "operation": "references", "language": "rust", "path": "src", "file": "lib.rs",
        "line": 1, "column": 25, "features": ["host"]
    });
    let mut inactive = reference.clone();
    inactive["features"] = json!([]);
    let native = json!({"operation":"definition","path":"src","file":"program/platform.rs","line":5,"column":15});
    let mut cross = native.clone();
    cross["target"] = json!(if cfg!(unix) {
        "x86_64-pc-windows-msvc"
    } else {
        "x86_64-unknown-linux-gnu"
    });
    let (url, gateway) = loopback(tool_round(
        &[
            ("native", "lookup_symbol", native),
            ("cross", "lookup_symbol", cross),
            ("enabled", "lookup_symbol", reference),
            ("disabled", "lookup_symbol", inactive),
            (
                "alternate",
                "lookup_symbol",
                json!({"operation":"definition","path":"src","file":"lib.rs","line":7,"column":23,"features":[]}),
            ),
            (
                "unreferenced",
                "lookup_symbol",
                json!({"operation":"definition","path":"src","file":"lib.rs","line":7,"column":8}),
            ),
            (
                "definition",
                "lookup_symbol",
                json!({
                    "operation":"definition", "path":"src", "file":"lib.rs", "line":7, "column":23, "features":["host"]
                }),
            ),
            (
                "ignored",
                "lookup_symbol",
                json!({
                    "operation":"references", "path":"src", "file":"ignored.rs", "line":1, "column":8
                }),
            ),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let src = dir.join("work/src");
    let source = concat!(
        "pub mod chosen { pub fn identify() {} }\n",
        "pub mod other { pub fn identify() {} }\n",
        "#[cfg(feature = \"selected\")]\n",
        "use chosen::identify as selected;\n",
        "#[cfg(not(feature = \"selected\"))]\n",
        "use other::identify as selected;\n",
        "pub fn consumer() { selected(); other::identify(); }\n",
    );
    fs::write(src.join("lib.rs"), source).unwrap();
    fs::create_dir(src.join("program")).unwrap();
    fs::write(
        src.join("program/platform.rs"),
        concat!(
            "mod local { pub fn resolve() {} }\n",
            "mod other { pub fn resolve() {} }\n",
            "#[cfg(unix)] use local::resolve as selected;\n",
            "#[cfg(not(unix))] use other::resolve as selected;\n",
            "fn main() { selected(); }\n"
        ),
    )
    .unwrap();
    fs::write(src.join(".gitignore"), "ignored.rs\n").unwrap();
    fs::write(src.join("ignored.rs"), "pub fn omitted() {}").unwrap();
    fs::write(src.join("Cargo.toml"),
        "[package]\nname='analysis-fixture'\nversion='0.0.0'\nedition='2021'\n[lib]\npath='lib.rs'\n[[bin]]\nname='platform'\npath='program/platform.rs'\n[features]\nhost=['selected']\nselected=[]\n",
    ).unwrap();
    let policy = dir.join("ops/symbols.yaml");
    fs::write(&policy, "version: 1\nrules:\n - {id: symbols, action: tool_call, match: {tool: lookup_symbol, path: src}, effect: approve}\n").unwrap();
    let result = exec(
        &dir,
        &[
            "-p",
            "find symbol uses",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&result), 0, "{}", err(&result));
    let requests = gateway.join().unwrap();
    let wire: serde_json::Value =
        serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let content = |id: &str| {
        wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"].as_str() == Some(id))
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert_eq!(
        content("enabled"),
        "src/lib.rs:4:13-4:21\nsrc/lib.rs:4:25-4:33\nsrc/lib.rs:7:21-7:29"
    );
    assert_eq!(
        content("disabled"),
        "src/lib.rs:4:13-4:21\nsrc/lib.rs:4:25-4:33"
    );
    let native_line = if cfg!(unix) { 1 } else { 2 };
    let cross_line = 3 - native_line;
    assert_eq!(
        content("native"),
        format!("src/program/platform.rs:{native_line}:20-{native_line}:27")
    );
    assert_eq!(
        content("cross"),
        format!("src/program/platform.rs:{cross_line}:20-{cross_line}:27")
    );
    assert_eq!(content("alternate"), "src/lib.rs:2:24-2:32");
    assert_eq!(content("definition"), "src/lib.rs:1:25-1:33");
    assert_eq!(content("unreferenced"), "src/lib.rs:7:8-7:16");
    assert!(
        content("ignored").contains("absent or excluded"),
        "{}",
        content("ignored")
    );
    assert_eq!(fs::read_to_string(src.join("lib.rs")).unwrap(), source);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires clang on the operator PATH"]
fn native_symbol_lookup_uses_the_selected_translation_unit() {
    use serde_json::json;
    let target = |select| json!({"operation":"definition","language":"c","path":"src","file":"app.c","line":2,"column":27,"select":select});
    let (url, gateway) = loopback(tool_round(
        &[
            ("host", "lookup_symbol", target("host.o")),
            ("embedded", "lookup_symbol", target("embedded.o")),
            (
                "overload",
                "lookup_symbol",
                json!({"operation":"references","language":"cpp","path":"src","file":"api.hpp","source":"app.cpp","line":1,"column":19}),
            ),
            (
                "overload-definition",
                "lookup_symbol",
                json!({"operation":"definition","language":"cpp","path":"src","file":"app.cpp","line":2,"column":44}),
            ),
            (
                "outside",
                "lookup_symbol",
                json!({"operation":"definition","language":"c","path":"src","file":"outside.c","line":2,"column":5}),
            ),
            ("unsupported", "lookup_symbol", target("unresolved.o")),
            (
                "sdk",
                "lookup_symbol",
                json!({"operation":"definition","language":"c","path":"src","file":"sdk.c","line":2,"column":10}),
            ),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let src = dir.join("work/src").canonicalize().unwrap();
    for name in ["host", "embedded"] {
        fs::create_dir(src.join(name)).unwrap();
        fs::write(
            src.join(name).join("platform.h"),
            "int target(void);\n#ifndef TARGET_ENABLED\n#error configuration required\n#endif\n",
        )
        .unwrap();
    }
    fs::write(
        src.join("app.c"),
        "#include \"platform.h\"\nint run(void) { return target(); }\n",
    )
    .unwrap();
    fs::write(
        src.join("api.hpp"),
        "struct Port { int load(int); int load(double); };\n",
    )
    .unwrap();
    fs::write(
        src.join("app.cpp"),
        "#include \"api.hpp\"\nint run(Port& p) { return p.load(1) + p.load(1.0); }\n",
    )
    .unwrap();
    let external = dir.join("ops/private.h");
    fs::write(
        src.join("sdk.c"),
        "#include <stdint.h>\nuint32_t value(void) { return 0; }\n",
    )
    .unwrap();
    let compiled = Command::new("clang")
        .args(["-fsyntax-only", "sdk.c"])
        .current_dir(&src)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{}", err(&compiled));
    fs::write(&external, "int hidden(void);\n").unwrap();
    fs::write(
        src.join("outside.c"),
        format!(
            "#include \"{}\"\nint f(void) {{ return hidden(); }}\n",
            external.display()
        ),
    )
    .unwrap();
    let database = json!([
        {"directory":src,"file":"app.c","arguments":["clang","-DTARGET_ENABLED=1","-Ihost","-c","app.c","-o","host.o"]},
        {"directory":src,"file":"app.c","arguments":["clang","-D","TARGET_ENABLED=1","-Iembedded","-c","app.c","-o","embedded.o"]},
        {"directory":src,"file":"app.c","arguments":["clang","-include","api.hpp","-Ihost","-c","app.c","-o","unresolved.o"]},
        {"directory":src,"file":"app.cpp","arguments":["clang++","-std=c++17","-c","app.cpp"]},
        {"directory":src,"file":"outside.c","arguments":["clang","-c","outside.c"]},
        {"directory":src,"file":"sdk.c","arguments":["clang","-c","sdk.c"]}
    ]);
    fs::write(src.join("compile_commands.json"), database.to_string()).unwrap();
    let policy = dir.join("ops/compiler.yaml");
    fs::write(&policy, "version: 1\nrules:\n - {id: symbols, action: tool_call, match: {tool: lookup_symbol, path: src}, effect: approve}\n").unwrap();
    let result = exec(
        &dir,
        &[
            "-p",
            "resolve target symbols",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&result), 0, "{}", err(&result));
    let requests = gateway.join().unwrap();
    let wire: serde_json::Value =
        serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let content = |id: &str| {
        wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["tool_call_id"].as_str() == Some(id))
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert_eq!(content("host"), "src/host/platform.h:1:5-1:11");
    assert_eq!(content("embedded"), "src/embedded/platform.h:1:5-1:11");
    assert_eq!(content("overload"), "src/app.cpp:2:29-2:33");
    assert_eq!(content("overload-definition"), "src/api.hpp:1:34-1:38");
    assert!(
        content("outside").contains("could not parse"),
        "{}",
        content("outside")
    );
    assert!(
        content("unsupported").contains("unsupported argument"),
        "{}",
        content("unsupported")
    );
    assert!(
        content("sdk").contains("SDK or standard library headers"),
        "{}",
        content("sdk")
    );
    fs::remove_dir_all(dir).unwrap();
}
