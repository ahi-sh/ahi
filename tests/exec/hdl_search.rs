use super::*;
use serde_json::{json, Value};

fn tool_content<'a>(wire: &'a Value, id: &str) -> &'a str {
    wire["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == id)
        .unwrap()["content"]
        .as_str()
        .unwrap()
}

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
    let content = |id| tool_content(&wire, id);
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

#[test]
#[ignore = "requires ast-grep and AHI_SYSTEMVERILOG_GRAMMAR pointing to a built SystemVerilog parser"]
fn systemverilog_grammar_searches_scoped_assignments_and_system_tasks() {
    let assignment = json!({
        "language": "systemverilog", "path": "src", "glob": "*.sv",
        "pattern": "module m; assign $DST = $SRC; endmodule",
        "selector": "continuous_assign", "inside": "module_declaration"
    });
    let mut preview = assignment.clone();
    preview["kind"] = json!("structural");
    preview["replacement"] = json!("assign $DST = ~$SRC;");
    let task = json!({
        "language": "verilog", "path": "src",
        "pattern": "module m; initial $display($VALUE); endmodule", "selector": "system_tf_call"
    });
    let (url, gateway) = loopback(tool_round(
        &[
            (
                "declaration",
                "search_code",
                json!({
                    "language": "systemverilog", "path": "src", "pattern": "typedef enum {RUN, STOP} $TYPE;"
                }),
            ),
            ("assignment", "search_code", assignment),
            ("task", "search_code", task),
            (
                "literal_system_task",
                "preview_replacement",
                json!({
                    "path": "src", "language": "systemverilog", "kind": "structural",
                    "metavariable_prefix": "µ", "selector": "system_tf_call",
                    "pattern": "module m; initial $DISPLAY(_Q, aQ, µVALUE); endmodule",
                    "replacement": "$REPORT(aQ, _Q, µVALUE)"
                }),
            ),
            ("preview", "preview_replacement", preview),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let source = concat!(
        "interface wiring(input wire d); wire q; assign q = d; endinterface\n",
        "module control(input wire d, output wire q);\n",
        "  /* 🌱é */ assign q = d;\n",
        "  // assign q = d;\n",
        "endmodule\n",
        "typedef enum {RUN, STOP} state_t;\n",
    );
    let src = dir.join("work/src");
    fs::write(src.join("control.sv"), source).unwrap();
    fs::write(src.join("ignored.sv"), source).unwrap();
    fs::write(src.join(".gitignore"), "ignored.sv\n").unwrap();
    fs::write(dir.join("work/outside.sv"), source).unwrap();
    fs::write(
        src.join("tasks.v"),
        concat!(
            "module tasks(input wire d);\n",
            "  initial $write(d);\n",
            "  initial $display(d);\n",
            "  initial $DISPLAY(_Q, aQ, d);\n",
            "  initial $DISPLAY(q, aQ, d);\n",
            "  initial $DISPLAY(_Q, q, d);\n",
            "  initial $OTHER(_Q, aQ, d);\n",
            "endmodule\n",
        ),
    )
    .unwrap();
    let policy = dir.join("ops/hardware.yaml");
    fs::write(&policy, "version: 2\ndefault_mode: read\nmodes:\n  read:\n    allow:\n      files:\n        - {tools: [search_code, preview_replacement], paths: [src]}\n").unwrap();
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
    let row = |id| {
        let content = tool_content(&wire, id);
        serde_json::from_str::<Value>(content).unwrap_or_else(|_| panic!("{id}: {content}"))
    };
    assert_eq!(
        row("declaration"),
        json!({
            "path": "src/control.sv", "source": "typedef enum {RUN, STOP} state_t;", "start": [6, 1], "end": [6, 34]
        })
    );
    assert_eq!(
        row("assignment"),
        json!({
            "path": "src/control.sv", "source": "assign q = d;", "start": [3, 13], "end": [3, 26]
        })
    );
    assert_eq!(
        row("task"),
        json!({
            "path": "src/tasks.v", "source": "$display(d)", "start": [3, 11], "end": [3, 22]
        })
    );
    let task_diff = tool_content(&wire, "literal_system_task");
    let changed_tasks: Vec<_> = task_diff
        .lines()
        .filter(|line| line.starts_with("+ ") || line.starts_with("- "))
        .collect();
    assert_eq!(
        changed_tasks,
        [
            "-  initial $DISPLAY(_Q, aQ, d);",
            "+  initial $REPORT(aQ, _Q, d);"
        ],
        "{task_diff}"
    );
    let diff = tool_content(&wire, "preview");
    let edits: Vec<_> = diff
        .lines()
        .filter(|line| line.starts_with("+ ") || line.starts_with("- "))
        .collect();
    assert_eq!(
        edits,
        ["-  /* 🌱é */ assign q = d;", "+  /* 🌱é */ assign q = ~d;"],
        "{diff}"
    );
    assert_eq!(fs::read_to_string(src.join("control.sv")).unwrap(), source);
    fs::remove_dir_all(dir).unwrap();
}
