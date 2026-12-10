use super::*;
use serde_json::{json, Value};

fn exercise(dir: &Path, calls: &[(&str, &str, Value)]) -> Value {
    let (url, gateway) = loopback(tool_round(calls, "done"));
    let registry = dir.join("state/models.json");
    let mut models: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    models["providers"]["local"]["baseUrl"] = json!(url);
    fs::write(registry, models.to_string()).unwrap();
    let policy = dir.join("ops/navigation.yaml");
    fs::write(&policy,"version: 2\ndefault_mode: read\nmodes:\n  read:\n    allow:\n      files:\n        - {tools: [inspect_source, read_file], paths: [src]}\n").unwrap();
    let result = exec(
        dir,
        &["-p", "inspect source", "--tools", policy.to_str().unwrap()],
    );
    assert_eq!(code(&result), 0, "{}", err(&result));
    let requests = gateway.join().unwrap();
    let wire: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let schema = wire["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| &tool["function"])
        .find(|function| function["name"] == "inspect_source")
        .unwrap();
    let operations = &schema["parameters"]["properties"]["operation"]["enum"];
    assert_eq!(
        operations,
        &json!(["outline", "trace_entry_point", "read_symbol"])
    );
    wire["messages"].clone()
}

fn result<'a>(messages: &'a Value, id: &str) -> &'a str {
    messages
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["tool_call_id"] == id)
        .unwrap()["content"]
        .as_str()
        .unwrap()
}

fn navigation(messages: &Value, id: &str) -> Value {
    let content = result(messages, id);
    serde_json::from_str(content).unwrap_or_else(|_| panic!("{id}: {content}"))
}

const TOP: &str = concat!(
    "module Top(input wire clk, reset, output reg state);\n",
    "  Child left(\n",
    "    .signal(clk)),\n",
    "    right(reset);\n",
    "  always @(posedge clk) begin : sample\n",
    "    if (reset) begin : clear_state\n",
    "      state <= 0;\n",
    "    end\n",
    "  end\n",
    "  Monitor monitor();\n",
    "endmodule\n",
);

#[test]
fn python_entries_and_nested_python_and_hdl_source_ranges() {
    let dir = fixture("http://127.0.0.1");
    let src = dir.join("work/src");
    fs::create_dir_all(src.join("app/src/device")).unwrap();
    fs::create_dir(src.join("standalone")).unwrap();
    fs::write(src.join("Top.v"), TOP).unwrap();
    fs::write(
        src.join("app/pyproject.toml"),
        "[project]\nname = 'device'\n[project.scripts]\ntool = 'device.cli:run'\n",
    )
    .unwrap();
    let marker = src.join("inspection_executed");
    fs::write(src.join("app/src/device/cli.py"),format!("class Device:\n    def report(self):\n        return 7\n\ndef run():\n    return 0\n\nopen({:?}, 'w').close()\n",marker.to_str().unwrap())).unwrap();
    fs::write(src.join("standalone/launch.py"),"import sys\n\ndef main():\n    name = sys.argv[1]\n    handler = globals()[name]\n    handler()\n\nif __name__ == '__main__':\n    main()\n").unwrap();
    fs::write(
        src.join("app/src/device/__main__.py"),
        "def start():\n    return 1\n\nif __name__ == '__main__':\n    start()\n",
    )
    .unwrap();
    let messages = exercise(
        &dir,
        &[
            (
                "py",
                "inspect_source",
                json!({"operation":"outline","language":"python","path":"src/app","source":"src/device/cli.py"}),
            ),
            (
                "console",
                "inspect_source",
                json!({"operation":"trace_entry_point","language":"python","path":"src/app","argv":["tool"]}),
            ),
            (
                "standalone",
                "inspect_source",
                json!({"operation":"trace_entry_point","language":"python","path":"src/standalone","argv":["python3","launch.py"]}),
            ),
            (
                "module",
                "inspect_source",
                json!({"operation":"trace_entry_point","language":"python","path":"src/app/src","argv":["python","-m","device"]}),
            ),
            (
                "hdl",
                "inspect_source",
                json!({"operation":"outline","language":"verilog","path":"src","source":"Top.v"}),
            ),
        ],
    );
    assert!(!marker.exists());
    let python = navigation(&messages, "py");
    let method = &python["declarations"][1];
    assert_eq!(
        (
            method["name"].as_str(),
            method["parent"].as_str(),
            method["kind"].as_str()
        ),
        (Some("report"), Some("Device"), Some("method"))
    );
    let console = navigation(&messages, "console");
    let steps = console["steps"].as_array().unwrap();
    assert!(steps
        .iter()
        .any(|step| step["path"] == "src/app/pyproject.toml"
            && step["line"] == 4
            && step["target"] == "device.cli:run"));
    assert!(steps
        .iter()
        .any(|step| step["path"] == "src/app/src/device/cli.py"
            && step["line"] == 5
            && step["name"] == "run"));
    let standalone = navigation(&messages, "standalone");
    assert!(standalone["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|step| step["kind"] == "main guard" && step["line"] == 8));
    assert!(standalone["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|step| step["name"] == "main" && step["line"] == 3 && step["call_line"] == 9));
    let dynamic = standalone["unresolved"]
        .as_array()
        .unwrap()
        .iter()
        .find(|site| site["line"] == 6)
        .unwrap();
    assert!(dynamic["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|input| input["line"] == 4 && input["expression"] == "sys.argv[1]"));
    let module = navigation(&messages, "module");
    assert!(module["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "start"
            && s["path"] == "src/app/src/device/__main__.py"
            && s["call_line"] == 5));
    let outline = navigation(&messages, "hdl");
    let rows = outline["declarations"].as_array().unwrap();
    let names: Vec<_> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "Top",
            "clk",
            "reset",
            "state",
            "left",
            "right",
            "sample",
            "clear_state",
            "monitor"
        ]
    );
    assert_eq!(rows[7]["parent"], "sample");
    assert_eq!(rows[7]["end_line"], 8);
    let instance = &rows[4];
    assert_eq!(instance["kind"], "instance");
    assert_eq!(instance["parent"], "Top");
    let page = |row: &Value| {
        let first = row["start_line"].as_u64().unwrap();
        json!({"path":row["path"],"offset":first,"limit":row["end_line"].as_u64().unwrap()-first+1})
    };
    let pages = exercise(
        &dir,
        &[
            ("method", "read_file", page(method)),
            ("instance", "read_file", page(instance)),
        ],
    );
    let method = result(&pages, "method");
    assert!(
        method.contains("def report(self):")
            && method.contains("return 7")
            && !method.contains("def run"),
        "{method}"
    );
    let instance = result(&pages, "instance");
    assert!(
        instance.contains("Child left(")
            && instance.contains(".signal(clk)")
            && !instance.contains("right("),
        "{instance}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires Verilator with --json-only support"]
fn hardware_navigation_preserves_instance_paths_to_shared_definitions() {
    let dir = fixture("http://127.0.0.1");
    let src = dir.join("work/src");
    fs::write(src.join("Top.sv"), TOP).unwrap();
    fs::write(
        src.join("Child.sv"),
        "module Child(input wire signal);\nendmodule\nmodule Monitor();\nendmodule\n",
    )
    .unwrap();
    let analysis = Command::new("verilator")
        .current_dir(&src)
        .args([
            "--json-only",
            "--no-std",
            "--top-module",
            "Top",
            "Top.sv",
            "Child.sv",
            "--json-only-output",
            "board.tree.json",
            "--json-only-meta-output",
            "board.tree.meta.json",
        ])
        .output()
        .unwrap();
    assert!(analysis.status.success(), "{}", err(&analysis));
    let query = json!({"language":"systemverilog","operation":"trace_entry_point","path":"src","config":"board.tree.json","argv":["verilator","--top-module","Top"]});
    let mut selected = query.clone();
    selected["symbol"] = json!("right");
    let mut conflict = query.clone();
    conflict["select"] = json!("Child");
    let messages = exercise(
        &dir,
        &[
            ("hierarchy", "inspect_source", query),
            ("named", "inspect_source", selected),
            ("conflict", "inspect_source", conflict),
        ],
    );
    let trace = navigation(&messages, "hierarchy");
    let steps = trace["steps"].as_array().unwrap();
    assert_eq!(steps[0]["instance"], "Top");
    assert_eq!(steps[0]["configuration"], "src/board.tree.json");
    let left = steps.iter().find(|s| s["instance"] == "Top.left").unwrap();
    let right = steps.iter().find(|s| s["instance"] == "Top.right").unwrap();
    assert_eq!(left["line"], 2);
    assert_eq!(right["line"], 4);
    assert_eq!(left["definition"], right["definition"]);
    assert_eq!(left["definition"]["path"], "src/Child.sv");
    assert_eq!(left["definition"]["line"], 1);
    assert_eq!(trace["unresolved"], json!([]));
    let named = navigation(&messages, "named");
    assert_eq!(named["steps"].as_array().unwrap().len(), 2);
    assert_eq!(named["steps"][1]["instance"], "Top.right");
    assert!(result(&messages, "conflict").contains("conflicts"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn python_outline_resumes_at_the_first_omitted_declaration() {
    let dir = fixture("http://127.0.0.1");
    let source: String = (0..750)
        .map(|index| format!("def handler_{index:04}():\n    return {index}\n"))
        .collect();
    fs::write(dir.join("work/src/generated.py"), source).unwrap();
    let mut query =
        json!({"operation":"outline","language":"python","path":"src","source":"generated.py"});
    let messages = exercise(&dir, &[("first", "inspect_source", query.clone())]);
    let first = navigation(&messages, "first");
    let next = first["next_offset"].as_u64().unwrap();
    assert_eq!(first["offset"], 1);
    assert_eq!(
        first["declarations"].as_array().unwrap().len() as u64,
        next - 1
    );
    query["offset"] = json!(next);
    let messages = exercise(&dir, &[("continue", "inspect_source", query)]);
    let second = navigation(&messages, "continue");
    let rows = second["declarations"].as_array().unwrap();
    assert_eq!(rows[0]["name"], format!("handler_{:04}", next - 1));
    assert_eq!(rows.last().unwrap()["name"], "handler_0749");
    assert!(second["next_offset"].is_null());
    fs::remove_dir_all(dir).unwrap();
}
