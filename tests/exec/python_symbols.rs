use super::*;
use serde_json::{json, Value};

#[test]
#[ignore = "requires Jedi in the operator Python 3 environment"]
fn python_symbol_lookup_follows_an_imported_alias_and_excludes_shadowing() {
    let lookup = |operation, file, line, column| {
        json!({
            "language":"python","operation":operation,"path":"src","file":file,
            "line":line,"column":column
        })
    };
    let (url, gateway) = loopback(tool_round(
        &[
            (
                "references",
                "lookup_symbol",
                lookup("references", "library.py", 1, 9),
            ),
            (
                "definition",
                "lookup_symbol",
                lookup("definition", "caller.py", 2, 7),
            ),
            (
                "ignored",
                "lookup_symbol",
                lookup("definition", "excluded.py", 1, 5),
            ),
        ],
        "done",
    ));
    let dir = fixture(&url);
    let src = dir.join("work/src");
    fs::write(
        src.join("library.py"),
        "def process(): pass\nraise RuntimeError('source executed')\n",
    )
    .unwrap();
    fs::write(
        src.join("caller.py"),
        "from library import process as send\n'🌱'; send()\ndef local(send):\n    send()\n",
    )
    .unwrap();
    fs::write(
        src.join("excluded.py"),
        "from library import process\nprocess()\n",
    )
    .unwrap();
    fs::write(src.join(".gitignore"), "excluded.py\n").unwrap();
    let policy = dir.join("ops/python.yaml");
    fs::write(&policy, "version: 2\ndefault_mode: review\nmodes:\n  review:\n    allow:\n      files:\n        - {tools: [lookup_symbol], paths: [src]}\n").unwrap();
    let result = exec(
        &dir,
        &[
            "-p",
            "look up Python symbols",
            "--tools",
            policy.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&result), 0, "{}", err(&result));
    let requests = gateway.join().unwrap();
    let wire: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let content = |id| {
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
        content("references"),
        "src/caller.py:1:21-1:28\nsrc/caller.py:2:7-2:11"
    );
    assert_eq!(content("definition"), "src/library.py:1:5-1:12");
    assert!(
        content("ignored").contains("absent or excluded"),
        "{}",
        content("ignored")
    );
    fs::remove_dir_all(dir).unwrap();
}
