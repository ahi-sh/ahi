use super::*;
use serde_json::{json, Value};

#[test]
#[ignore = "requires ast-grep on the operator PATH"]
fn scoped_structural_search_and_replacement_previews() {
    let search = |language, pattern| json!({"path":"src","language":language,"pattern":pattern});
    let (url, gateway) = loopback(tool_round(
        &[
            (
                "literal",
                "search_files",
                json!({"path":"src","glob":"*.py","pattern":"emit(","literal":true}),
            ),
            ("structural", "search_code", search("python", "emit($X)")),
            (
                "limited",
                "search_code",
                json!({"path":"src","language":"python","pattern":"emit($X)","limit":1}),
            ),
            ("rust", "search_code", search("rust", "$X.emit($Y)")),
            (
                "inside_impl",
                "search_code",
                json!({"path":"src","language":"rust","pattern":"$X.emit($Y)","inside":"impl_item"}),
            ),
            (
                "invalid_inside",
                "search_code",
                json!({"path":"src","language":"rust","pattern":"$X.emit($Y)","inside":"nonexistent_node_type","glob":"empty*.rs"}),
            ),
            (
                "scoped_rewrite",
                "preview_replacement",
                json!({"path":"src","kind":"structural","language":"rust","pattern":"$X.emit($Y);","selector":"call_expression","inside":"impl_item","replacement":"$X.record($Y)"}),
            ),
            ("c", "search_code", search("c", "emit($X);")),
            (
                "positions",
                "search_code",
                json!({"path":"src","language":"c","pattern":"emit($X);","selector":"call_expression"}),
            ),
            ("incomplete", "search_code", search("c", "emit($X)")),
            ("broken", "search_code", search("c", "if (")),
            ("cpp", "search_code", search("cpp", "$X.emit($Y)")),
            (
                "rewrite",
                "preview_replacement",
                json!({"path":"src","kind":"structural","language":"python","pattern":"emit($X)","replacement":"record($X)"}),
            ),
            (
                "selected",
                "preview_replacement",
                json!({"path":"src","kind":"structural","language":"c","pattern":"emit($X);","selector":"call_expression","replacement":"record($X)"}),
            ),
            (
                "raw",
                "preview_replacement",
                json!({"path":"src","kind":"literal","glob":"*.py","pattern":"emit","replacement":"raw$1"}),
            ),
            (
                "regex",
                "preview_replacement",
                json!({"path":"src","kind":"regex","glob":"*.py","pattern":"emit[(]([0-9])[)]","replacement":"count($1)"}),
            ),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let src = dir.join("work/src");
    let python = "label = '🌱'; emit(1)\nemit(\n    2\n)\n# emit(3)\nexample = 'emit(4)'\n";
    for (name, source) in [
        ("script.py", python),
        ("ignored.py", "emit(9)"),
        ("main.c", "void f(){emit(1); x = emit(2);}"),
        ("method.cpp", "void f(){obj.emit(1);}"),
        (
            "lib.rs",
            "impl Widget { fn f(&self){ self.emit(1); } }\nfn free(){ other.emit(2); }",
        ),
        (".gitignore", "ignored.py\n"),
    ] {
        fs::write(src.join(name), source).unwrap();
    }
    fs::write(dir.join("work/outside.py"), "emit(10)").unwrap();
    let policy = dir.join("ops/search.yaml");
    fs::write(&policy,"version: 2\ndefault_mode: search\nmodes:\n  search:\n    allow:\n      files:\n        - {tools: [search_files, search_code, preview_replacement], paths: [src]}\n").unwrap();
    let result = exec(
        &dir,
        &["-p", "find calls", "--tools", policy.to_str().unwrap()],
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
    let rows: Vec<Value> = content("structural")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{line}")))
        .collect();
    assert_eq!(
        rows,
        vec![
            json!({"path":"src/script.py","start":[1,15],"end":[1,22],"source":"emit(1)"}),
            json!({"path":"src/script.py","start":[2,1],"end":[4,2],"source":"emit(\n    2\n)"})
        ]
    );
    assert!(content("literal").contains("# emit(3)") && content("literal").contains("emit(4)"));
    assert!(
        content("limited").contains("results truncated")
            && !content("limited").contains("ignored.py")
    );
    let sources = |id: &str| -> Vec<Value> {
        content(id)
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap_or_else(|_| panic!("{id} {line}"))
                    ["source"]
                    .clone()
            })
            .collect()
    };
    assert_eq!(sources("inside_impl"), vec![json!("self.emit(1)")]);
    assert!(
        content("invalid_inside").contains("inside node kind"),
        "{}",
        content("invalid_inside")
    );
    assert!(content("scoped_rewrite").contains("+impl Widget { fn f(&self){ self.record(1); } }"));
    assert!(!content("scoped_rewrite").contains("other.record(2)"));
    assert_eq!(
        sources("rust"),
        vec![json!("self.emit(1)"), json!("other.emit(2)")]
    );
    assert_eq!(sources("cpp"), vec![json!("obj.emit(1)")]);
    assert_eq!(sources("c"), vec![json!("emit(1);")]);
    assert_eq!(
        sources("positions"),
        vec![json!("emit(1)"), json!("emit(2)")]
    );
    assert_eq!(
        content("incomplete"),
        "[no matches; the pattern parses as macro_type_specifier]"
    );
    assert!(
        content("broken").contains("syntax error"),
        "{}",
        content("broken")
    );
    assert!(content("rewrite").contains("+record(2)"));
    assert!(content("selected").contains("+void f(){record(1); x = record(2);}"));
    assert!(content("raw").contains("raw$1(1)") && content("regex").contains("count(1)"));
    assert_eq!(fs::read_to_string(src.join("script.py")).unwrap(), python);
    fs::remove_dir_all(dir).unwrap();
}
