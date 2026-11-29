use super::*;
use serde_json::{json, Value};

#[cfg(unix)]
fn run(cwd: &Path, program: &str, args: &[&str]) -> Output {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        err(&output)
    );
    output
}

#[cfg(unix)]
#[test]
#[ignore = "requires local Clang, uv, Cargo, Icarus Verilog, Verilator and Yosys"]
fn verify_build_context_against_selected_toolchains() {
    let native = json!({"language":"c","source":"main.c","select":"native.o","header":"platform.h","dependency_file":"native.d","include_trace_file":"native.trace"});
    let embedded = json!({"language":"c","source":"main.c","entry":1,"header":"platform.h","dependency_file":"embedded.d","include_trace_file":"embedded.trace"});
    let transitive = json!({"language":"c","source":"indirect.c","header":"platform.h","dependency_file":"indirect.d","include_trace_file":"indirect.trace"});
    let python = json!({"language":"python","config":"runtime.json","source":"scripts/inspect.py","select":"device"});
    let rust = |capture, features| json!({"language":"rust","config":capture,"source":"src/main.rs","select":"probe","argv":features,"tool_version_file":"rust.version","compiler_trace_file":format!("{capture}.trace")});
    let default = [
        "cargo",
        "build",
        "--offline",
        "--message-format=json",
        "--bin",
        "probe",
    ];
    let enabled = [default.as_slice(), &["--features", "embedded"]].concat();
    let hdl = |value: &str| json!({"language":"systemverilog","argv":["iverilog","-g2012","-s","system",&format!("-Psystem.WIDTH={value}"),"-o","image","-f","files.f"],"tool_version_file":"iverilog.version"});
    let calls = [
        ("native", "inspect_build_context", native),
        ("embedded", "inspect_build_context", embedded),
        ("transitive", "inspect_build_context", transitive),
        ("python", "inspect_build_context", python),
        (
            "python-module",
            "inspect_build_context",
            json!({"language":"python","config":"module.json","source":"scripts/inspect.py","select":"device"}),
        ),
        (
            "rust-default",
            "inspect_build_context",
            rust("default.jsonl", default.to_vec()),
        ),
        (
            "rust-feature",
            "inspect_build_context",
            rust("feature.jsonl", enabled.clone()),
        ),
        ("narrow", "inspect_build_context", hdl("8")),
        ("wide", "inspect_build_context", hdl("32")),
        (
            "verilator",
            "inspect_build_context",
            json!({"language":"systemverilog","argv":["verilator","-f","verilator.f"]}),
        ),
        (
            "synthesis",
            "inspect_build_context",
            json!({"language":"verilog","argv":["yosys","-s","build.ys"],"tool_version_file":"yosys.version"}),
        ),
    ];
    let (url, gateway) = loopback(tool_round(&calls, "done"));
    let dir = fixture(&url);
    let work = dir.join("work").canonicalize().unwrap();
    let host = out(&run(&work, "clang", &["-dumpmachine"]))
        .trim()
        .to_string();
    fs::write(
        work.join("main.c"),
        "#include \"platform.h\"\nint main(void){return PLATFORM;}\n",
    )
    .unwrap();
    fs::write(work.join("indirect.c"),"#if 0\n#include \"platform.h\"\n#endif\n#include \"wrapper.h\"\nint main(void){return PLATFORM;}\n").unwrap();
    fs::write(work.join("wrapper.h"), "#include \"platform.h\"\n").unwrap();
    let mut database = Vec::new();
    for (label, triple, source, include) in [
        ("native", host.as_str(), "main.c", "native"),
        ("embedded", "arm-none-eabi", "main.c", "embedded"),
        ("indirect", host.as_str(), "indirect.c", "native"),
    ] {
        fs::create_dir_all(work.join(include)).unwrap();
        fs::write(
            work.join(include).join("platform.h"),
            if include == "native" {
                "#define PLATFORM 1\n"
            } else {
                "#define PLATFORM 2\n"
            },
        )
        .unwrap();
        let (dep, obj) = (format!("{label}.d"), format!("{label}.o"));
        let args = [
            "clang",
            "-target",
            triple,
            "-ffreestanding",
            "-nostdinc",
            "-I",
            include,
            "-H",
            "-MMD",
            "-MF",
            &dep,
            "-c",
            source,
            "-o",
            &obj,
        ];
        let output = run(&work, "clang", &args[1..]);
        fs::write(work.join(format!("{label}.trace")), output.stderr).unwrap();
        database.push(json!({"file":source,"directory":work,"arguments":args,"output":obj}));
    }
    fs::write(
        work.join("compile_commands.json"),
        serde_json::to_vec(&database).unwrap(),
    )
    .unwrap();
    run(&work, "uv", &["venv", "--offline", "--no-project", "venv"]);
    let python = [
        "run",
        "--no-project",
        "--offline",
        "--python",
        "venv/bin/python",
        "python",
    ];
    let probe = |args: &[&str]| run(&work, "uv", &[python.as_slice(), args].concat());
    let packages = out(&probe(&[
        "-c",
        "import sysconfig; print(sysconfig.get_path('purelib'))",
    ]));
    fs::write(
        Path::new(packages.trim()).join("device.py"),
        "origin = 'environment'\n",
    )
    .unwrap();
    fs::create_dir(work.join("scripts")).unwrap();
    fs::write(work.join("scripts/device.py"), "origin = 'beside script'\n").unwrap();
    fs::write(work.join("scripts/inspect.py"),r#"import sys, os, json, device
print(json.dumps(dict(argv=sys.orig_argv, source=sys.argv[0], executable=sys.executable, version=sys.version, cwd=os.getcwd(), prefix=sys.prefix, base_prefix=sys.base_prefix, search_path=sys.path, modules={"device":device.__file__})))
"#).unwrap();
    let observation: Value =
        serde_json::from_slice(&probe(&["scripts/inspect.py"]).stdout).unwrap();
    fs::write(work.join("runtime.json"), observation.to_string()).unwrap();
    let module = probe(&["-m", "scripts.inspect"]);
    fs::write(work.join("module.json"), &module.stdout).unwrap();
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n[features]\nembedded=[]\n",
    )
    .unwrap();
    fs::write(work.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        work.join("rust.version"),
        run(&work, "rustc", &["-vV"]).stdout,
    )
    .unwrap();
    for (args, capture, has_feature) in [
        (default.to_vec(), "default.jsonl", false),
        (enabled, "feature.jsonl", true),
    ] {
        let output = run(&work, "cargo", &[&args[1..], &["-vv"]].concat());
        assert_eq!(
            err(&output)
                .lines()
                .filter(|line| line.contains("Running") && line.contains("rustc"))
                .any(|line| line.contains(r#"--cfg 'feature="embedded"'"#)),
            has_feature
        );
        fs::write(work.join(format!("{capture}.trace")), output.stderr).unwrap();
        fs::write(work.join(capture), output.stdout).unwrap();
    }
    fs::write(
        work.join("system.sv"),
        "module system #(parameter WIDTH=1)(); initial $display(\"WIDTH=%0d\",WIDTH); endmodule\n",
    )
    .unwrap();
    fs::write(work.join("files.f"), "+incdir+native\nsystem.sv\n").unwrap();
    fs::write(
        work.join("iverilog.version"),
        run(&work, "iverilog", &["-V"]).stdout,
    )
    .unwrap();
    for width in ["8", "32"] {
        run(
            &work,
            "iverilog",
            &[
                "-g2012",
                "-s",
                "system",
                &format!("-Psystem.WIDTH={width}"),
                "-o",
                "image",
                "-f",
                "files.f",
            ],
        );
        assert_eq!(
            out(&run(&work, "vvp", &["image"])).trim(),
            format!("WIDTH={width}")
        );
    }
    fs::write(
        work.join("verilator.f"),
        "--top-module system\n-GWIDTH=8\nsystem.sv\n",
    )
    .unwrap();
    run(&work, "verilator", &["--lint-only", "-f", "verilator.f"]);
    fs::write(work.join("synth.v"),"module design_unit #(parameter WIDTH=1)(output [WIDTH-1:0] result); assign result = 0; endmodule\n").unwrap();
    fs::write(work.join("build.ys"),"read_verilog synth.v\nchparam -set WIDTH 12 design_unit\nsynth -top design_unit\nwrite_json synthesis.json\n").unwrap();
    fs::write(
        work.join("yosys.version"),
        run(&work, "yosys", &["-V"]).stdout,
    )
    .unwrap();
    run(&work, "yosys", &["-s", "build.ys"]);
    let netlist: Value =
        serde_json::from_slice(&fs::read(work.join("synthesis.json")).unwrap()).unwrap();
    assert_eq!(
        netlist["modules"]["design_unit"]["ports"]["result"]["bits"]
            .as_array()
            .unwrap()
            .len(),
        12
    );
    let policy = dir.join("ops/build.yaml");
    fs::write(&policy,"version: 2\ndefault_mode: build\nmodes:\n  build:\n    allow:\n      tools: [inspect_build_context]\n").unwrap();
    let output = exec(
        &dir,
        &[
            "-p",
            "inspect configurations",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&output), 0, "{}", err(&output));
    let requests = gateway.join().unwrap();
    let body: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let result = |id: &str| {
        let content = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap();
        serde_json::from_str::<Value>(content).unwrap_or_else(|_| panic!("{id}: {content}"))
    };
    let native_query = calls[0].2.to_string();
    let direct = ahi(&dir)
        .args(["tools", "inspect-build-context", native_query.as_str()])
        .output()
        .unwrap();
    assert_eq!(code(&direct), 0, "{}", err(&direct));
    assert_eq!(
        serde_json::from_slice::<Value>(&direct.stdout).unwrap(),
        result("native")
    );
    let rejected = ahi(&dir)
        .args([
            "tools",
            "inspect-build-context",
            r#"{"language":"python","config":"../state/models.json"}"#,
        ])
        .output()
        .unwrap();
    assert_ne!(code(&rejected), 0);
    assert!(rejected.stdout.is_empty());
    for (i, label) in ["native", "embedded"].iter().enumerate() {
        let answer = result(label);
        assert_eq!(answer["inspection_directory"], json!(work));
        assert_eq!(answer["context"]["working_directory"], json!(work));
        assert_eq!(answer["context"]["compile_argv"], database[i]["arguments"]);
        assert_eq!(
            answer["context"]["resolved_direct_header"],
            json!(work.join(label).join("platform.h"))
        );
        assert_eq!(
            answer["context"]["ordered_explicit_includes"],
            json!([["-I", work.join(label)]])
        );
    }
    assert!(result("transitive")["context"]["resolved_direct_header"].is_null());
    assert_eq!(
        result("transitive")["context"]["matching_compiled_header"],
        json!(work.join("native/platform.h"))
    );
    let py = result("python");
    assert_eq!(py["context"]["interpreter"], observation["executable"]);
    assert_eq!(
        py["context"]["module_origin"],
        json!(work.join("scripts/device.py"))
    );
    assert_ne!(py["context"]["virtual_environment"], Value::Null);
    assert_eq!(
        result("python-module")["context"]["module_origin"],
        json!(Path::new(packages.trim()).join("device.py"))
    );
    let rust_context = result("rust-default");
    let compiler_host = out(&run(&work, "rustc", &["-vV"]))
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap()
        .to_owned();
    assert_eq!(rust_context["context"]["compilation_target"], compiler_host);
    assert!(rust_context["context"]["compiler_path"]
        .as_str()
        .is_some_and(|path| Path::new(path).file_stem().is_some_and(|s| s == "rustc")));
    assert_eq!(rust_context["context"]["features"], json!([]));
    assert_eq!(
        result("rust-feature")["context"]["features"],
        json!(["embedded"])
    );
    for (id, width) in [("narrow", "8"), ("wide", "32")] {
        let result = result(id);
        let cfg = &result["context"]["configuration"];
        assert_eq!(cfg["top_modules"][0]["value"], "system");
        assert_eq!(
            cfg["sources"][0],
            json!({"value":"system.sv","from":"files.f:2"})
        );
        assert_eq!(
            cfg["parameter_overrides"][0]["value"],
            format!("system.WIDTH={width}")
        );
    }
    let verilator = result("verilator");
    assert_eq!(
        verilator["context"]["configuration"]["top_modules"][0],
        json!({"value":"system","from":"verilator.f:1"})
    );
    assert_eq!(
        verilator["context"]["configuration"]["parameter_overrides"][0],
        json!({"value":"WIDTH=8","from":"verilator.f:2"})
    );
    let synthesis = result("synthesis");
    let config = &synthesis["context"]["configuration"];
    assert_eq!(
        config["sources"][0],
        json!({"from":"build.ys:1","value":"synth.v"})
    );
    assert_eq!(
        config["parameter_overrides"][0],
        json!({"from":"build.ys:2","value":"design_unit.WIDTH=12"})
    );
    assert_eq!(
        config["top_modules"][0],
        json!({"from":"build.ys:3","value":"design_unit"})
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn build_inspection_uses_only_evidence_under_the_policy_scope() {
    let context = |path| json!({"language":"python","path":path});
    let (url, gateway) = loopback(tool_round(
        &[
            ("checkout", "inspect_build_context", context("src/checkout")),
            (
                "nested",
                "inspect_build_context",
                context("src/checkout/component"),
            ),
            ("gitdir", "inspect_build_context", context("src/linked")),
            ("outside", "inspect_build_context", context("private")),
            (
                "filelist",
                "inspect_build_context",
                json!({"language":"verilog","path":"src","argv":["iverilog","-f","../private/list.f"]}),
            ),
        ],
        "done",
    ));
    let directory = fixture(&url);
    let work = directory.join("work");
    let checkout = work.join("src/checkout");
    let repo = git2::Repository::init(&checkout).unwrap();
    let builder = repo.treebuilder(None).unwrap();
    let tree = repo.find_tree(builder.write().unwrap()).unwrap();
    let author = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let revision = repo
        .commit(Some("HEAD"), &author, &author, "fixture", &tree, &[])
        .unwrap()
        .to_string();
    fs::create_dir(checkout.join("component")).unwrap();
    fs::create_dir(work.join("src/linked")).unwrap();
    fs::write(
        work.join("src/linked/.git"),
        format!("gitdir: {}\n", repo.path().display()),
    )
    .unwrap();
    fs::create_dir(work.join("private")).unwrap();
    fs::write(work.join("private/list.f"), "private-file-list-marker.sv").unwrap();
    let policy = directory.join("ops/inspection.yaml");
    fs::write(&policy,"version: 1\nrules:\n  - {id: inspect, action: tool_call, match: {tool: inspect_build_context, path: src}, effect: approve}\n").unwrap();
    let output = exec(
        &directory,
        &[
            "-p",
            "inspect source context",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&output), 0, "{}", err(&output));
    let requests = gateway.join().unwrap();
    let body: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let result = |id| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"].as_str() == Some(id))
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    let revision_of = |id| {
        serde_json::from_str::<Value>(result(id)).unwrap()["checkout_revision_at_inspection"]
            .clone()
    };
    assert_eq!(revision_of("checkout"), revision);
    assert_eq!(revision_of("nested"), Value::Null);
    assert_eq!(revision_of("gitdir"), Value::Null);
    assert!(result("outside").contains("denied"));
    assert!(result("filelist").starts_with("error:"));
    assert!(!requests[1].contains("private-file-list-marker"));
    drop(tree);
    drop(builder);
    drop(repo);
    fs::remove_dir_all(directory).unwrap();
}
