use super::*;
use serde_json::{json, Value};

#[test]
#[ignore = "requires Verilator with --json-only support"]
fn selected_hdl_port_and_multiline_instance() {
    let lookup = |config, operation, file, line, column| json!({"language":"systemverilog","path":"src","config":config,"file":file,"operation":operation,"line":line,"column":column});
    let structural = |language, glob| json!({"language":language,"path":"src","glob":glob,"pattern":"Child $INSTANCE(.clk($SIGNAL));"});
    let (url, gateway) = loopback(tool_round(
        &[
            ("sv", "search_code", structural("systemverilog", "*.sv")),
            ("v", "search_code", structural("verilog", "*.v")),
            (
                "params",
                "search_code",
                json!({"language":"verilog","path":"src","glob":"*.v","pattern":"Child #(.WIDTH($W)) $INSTANCE(.rst, $$$);"}),
            ),
            (
                "host",
                "lookup_symbol",
                lookup("native.tree.json", "definition", "top.sv", 3, 6),
            ),
            (
                "target",
                "lookup_symbol",
                lookup("target.tree.json", "definition", "top.sv", 3, 6),
            ),
            (
                "references",
                "lookup_symbol",
                lookup("native.tree.json", "references", "native.sv", 1, 26),
            ),
            (
                "inactive",
                "lookup_symbol",
                lookup("native.tree.json", "definition", "target.sv", 2, 26),
            ),
            (
                "rewrite",
                "preview_replacement",
                json!({"path":"src","kind":"structural","language":"verilog","glob":"*.v","pattern":"Child $INSTANCE(.clk($SIGNAL));","replacement":"Child $INSTANCE(.clock($SIGNAL));"}),
            ),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let src = dir.join("work/src");
    let top =
        "module Top(input logic a);\n  Child u(\n    .clk(a));\n  Other v(.clk(a));\nendmodule\n";
    let legacy = concat!(
        "module Old(input wire x);\n",
        "  Child old(.clk(x));\n",
        "  Child #(.WIDTH(8)) wide[1:0](.rst, .clk(x));\n",
        "  // Child commented(.clk(x));\nendmodule\n"
    );
    for (name, text) in [
        ("top.sv", top),
        ("legacy.v", legacy),
        ("native.sv", "module Child(input logic clk); endmodule\n"),
        (
            "target.sv",
            "`ifdef TARGET\nmodule Child(input logic clk); endmodule\n`endif\n",
        ),
        ("other.sv", "module Other(input logic clk); endmodule\n"),
    ] {
        fs::write(src.join(name), text).unwrap();
    }
    for config in ["native", "target"] {
        let list = format!("{config}.f");
        fs::write(
            src.join(&list),
            format!(
                "{}\n{config}.sv\nother.sv\ntop.sv\n",
                if config == "target" {
                    "+define+TARGET"
                } else {
                    ""
                }
            ),
        )
        .unwrap();
        let output = Command::new("verilator")
            .current_dir(&src)
            .args([
                "--json-only",
                "--no-std",
                "--top-module",
                "Top",
                "-f",
                &list,
                "--json-only-output",
                &format!("{config}.tree.json"),
                "--json-only-meta-output",
                &format!("{config}.tree.meta.json"),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", err(&output));
    }
    let policy = dir.join("ops/hardware.yaml");
    fs::write(&policy,"version: 2\ndefault_mode: read\nmodes:\n  read:\n    allow:\n      files:\n        - {tools: [search_code, lookup_symbol, preview_replacement], paths: [src]}\n").unwrap();
    let result = exec(
        &dir,
        &[
            "-p",
            "inspect hardware",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&result), 0, "{}", err(&result));
    let requests = gateway.join().unwrap();
    let wire: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let content = |id: &str| {
        wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"].as_str() == Some(id))
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert_eq!(
        serde_json::from_str::<Value>(content("sv")).unwrap()["source"],
        "Child u(\n    .clk(a));"
    );
    let instances: Vec<Value> = content("v")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(instances.len(), 2);
    assert_eq!(instances[0]["source"], "Child old(.clk(x));");
    assert_eq!(
        instances[1]["source"],
        "Child #(.WIDTH(8)) wide[1:0](.rst, .clk(x));"
    );
    assert_eq!(
        serde_json::from_str::<Value>(content("params")).unwrap()["source"],
        "Child #(.WIDTH(8)) wide[1:0](.rst, .clk(x));"
    );
    assert_eq!(content("host"), "src/native.sv:1:26-1:29");
    assert_eq!(content("target"), "src/target.sv:2:26-2:29");
    assert_eq!(content("references"), "src/top.sv:3:6-3:9");
    assert!(content("inactive").contains("no indexed named port"));
    assert!(content("rewrite").contains("+  Child old(.clock(x));"));
    assert!(!content("rewrite")
        .lines()
        .any(|line| line.starts_with('-') && line.contains("WIDTH")));
    assert_eq!(fs::read_to_string(src.join("legacy.v")).unwrap(), legacy);
    fs::remove_dir_all(dir).unwrap();
}
