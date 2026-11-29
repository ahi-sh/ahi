use super::*;

fn tool_result(request: &str, id: &str) -> String {
    let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == id)
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
#[ignore = "requires a local OpenSSH server and /usr/bin/python3"]
fn remote_diagnostics_identify_command_outcome_and_verify_source_links() {
    let argv = json!([
        "/usr/bin/python3",
        "probe.py",
        "two words",
        "--token",
        "example-private-value"
    ]);
    let local = json!({"argv":argv, "diagnostics":{"target":"validation"}});
    let mut remote = local.clone();
    remote["target"] = json!("board");
    let mut exit_255 = remote.clone();
    exit_255["argv"][2] = json!("exit255");
    let mut quiet = remote.clone();
    quiet["argv"][2] = json!("quiet");
    quiet["timeout"] = json!(2);
    let mut requests = tool_round(
        &[
            ("local", "run_command", local),
            ("remote", "run_command", remote.clone()),
            ("exit255", "run_command", exit_255),
            ("quiet", "run_command", quiet.clone()),
        ],
        "done",
    );
    let mut partial = quiet;
    partial["argv"][2] = json!("partial");
    requests.extend(tool_round(
        &[
            ("changed", "run_command", remote.clone()),
            ("partial", "run_command", partial),
        ],
        "done",
    ));
    for id in ["repaired", "disconnected"] {
        requests.extend(tool_round(&[(id, "run_command", remote.clone())], "done"));
    }
    let (url, gateway) = loopback(requests);
    let dir = fixture(&url).canonicalize().unwrap();
    let private = tempfile::tempdir().unwrap();
    let client = private.path().canonicalize().unwrap().join("operator");
    let server = LoopbackSsh::start(&client);
    let board = private
        .path()
        .canonicalize()
        .unwrap()
        .join("board user's checkout");
    fs::create_dir(&board).unwrap();
    let work = dir.join("work");
    let script = r#"import sys
if sys.argv[1] in ("quiet", "partial"):
    if sys.argv[1] == "partial":
        print("interrupted measurement", flush=True)
    import time
    open("started", "w").close()
    time.sleep(4)
    sys.exit()
if sys.argv[1] == "exit255":
    print('{"status": 0, "fingerprints": {}}')
    sys.exit(255)
assert sys.argv[1:4] == ["two words", "--token", "example-private-value"]
print("x" * 90000, file=sys.stderr)
raise ValueError("outside permitted range")
"#;
    fs::write(board.join("probe.py"), script).unwrap();
    fs::write(work.join("probe.py"), script).unwrap();
    let target = json!({"host":"127.0.0.1","port":server.port,"user":server.user,"directory":board,
                        "source_mapping":{"local_directory":work,"files":["probe.py"]}});
    fs::write(
        dir.join("state/ssh-targets.json"),
        json!({"board":target}).to_string(),
    )
    .unwrap();
    let policy = dir.join("ops/commands.yaml");
    fs::write(&policy, r#"version: 1
rules:
  - {id: board, action: command, match: {ssh_target: board, argv: ['/usr/bin/python3', 'probe.py']}, effect: approve}
  - {id: local, action: command, match: {argv: ['/usr/bin/python3', 'probe.py']}, effect: approve}
"#).unwrap();
    let first = run_session(&dir, &client, &policy);
    assert_eq!(code(&first), 0, "{}", err(&first));
    fs::write(work.join("probe.py"), "print('working copy changed')\n").unwrap();
    let changed = command_session(&dir, &client, &policy)
        .env("AHI_COMMAND_DIAGNOSTIC_LOGS", "1")
        .output()
        .unwrap();
    assert_eq!(code(&changed), 0, "{}", err(&changed));
    fs::write(board.join("probe.py"), "print('repaired')\n").unwrap();
    let repaired = run_session(&dir, &client, &policy);
    assert_eq!(code(&repaired), 0, "{}", err(&repaired));
    drop(server);
    let disconnected = command_session(&dir, &client, &policy)
        .env("AHI_COMMAND_DIAGNOSTIC_LOGS", "1")
        .output()
        .unwrap();
    assert_eq!(code(&disconnected), 0, "{}", err(&disconnected));
    let wire = gateway.join().unwrap();
    let report = |round: usize, id: &str| {
        let content = tool_result(&wire[round], id);
        serde_json::from_str::<Value>(&content).unwrap_or_else(|_| panic!("{id}: {content}"))
    };
    let local = report(1, "local");
    let remote = report(1, "remote");
    for (value, directory) in [(&local, &work), (&remote, &board)] {
        assert_eq!(value["exit_code"], 1, "{value}");
        assert_eq!(value["cwd"], json!(directory));
        assert_eq!(value["selected_target"], "validation");
        assert_eq!(value["abbreviated"], true);
        assert!(value["raw_output"].is_null());
        assert!(!value.to_string().contains("example-private-value"));
        assert_eq!(value["commands"][0]["argv"][2], "two words");
        let diagnostic = &value["diagnostics"][0];
        assert!(
            diagnostic["message"]
                .as_str()
                .unwrap()
                .contains("outside permitted range"),
            "{value}"
        );
        assert_eq!(
            diagnostic["primary"]["path"],
            json!(directory.join("probe.py"))
        );
    }
    assert_eq!(
        remote["execution_host"],
        out(&Command::new("uname").arg("-n").output().unwrap()).trim()
    );
    assert_eq!(remote["ssh_target"], "board");
    assert_eq!(
        remote["diagnostics"][0]["primary"]["verified_local_path"],
        json!(work.join("probe.py"))
    );
    assert_eq!(report(1, "exit255")["exit_code"], 255);
    let interruption = tool_result(&wire[1], "quiet");
    assert!(
        interruption.contains("timed out") && interruption.contains("outcome is unknown"),
        "{interruption}"
    );
    assert!(board.join("started").is_file());
    let partial = tool_result(&wire[3], "partial");
    let (_, record) = partial
        .split_once("Partial output: ")
        .unwrap_or_else(|| panic!("{partial}"));
    let record: Value = serde_json::from_str(record).unwrap();
    assert_eq!(record["complete"], false);
    assert_eq!(record["location"], "SSH client host");
    let partial_stdout = Path::new(record["stdout"].as_str().unwrap());
    assert_eq!(
        fs::read(partial_stdout).unwrap(),
        b"interrupted measurement\n"
    );
    let changed = report(3, "changed");
    assert!(
        changed["diagnostics"][0]["primary"]["verified_local_path"].is_null(),
        "{changed}"
    );
    assert_eq!(changed["raw_output"]["location"], "SSH client host");
    let raw = Path::new(changed["raw_output"]["stderr"].as_str().unwrap());
    assert!(raw.starts_with(dir.join("state")), "{}", raw.display());
    assert_eq!(
        fs::read_dir(raw.parent().unwrap().parent().unwrap())
            .unwrap()
            .count(),
        2
    );
    let bytes = fs::read(raw).unwrap();
    assert!(
        bytes.starts_with(b"xxxxxxxx") && bytes.ends_with(b"ValueError: outside permitted range\n")
    );
    let repaired = report(5, "repaired");
    assert_eq!(repaired["exit_code"], 0);
    assert_eq!(repaired["diagnostics"], json!([]));
    let message = tool_result(&wire[7], "disconnected");
    assert!(
        message.contains("SSH transport failed") && !message.contains("255"),
        "{message}"
    );
    let audit: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert!(!audit["ledger"]
        .to_string()
        .contains("example-private-value"));
    let audit: Value = serde_json::from_slice(&disconnected.stdout).unwrap();
    assert!(
        audit["ledger"][0]["ran"].is_null() && audit["ledger"][0]["exit_code"].is_null(),
        "{audit}"
    );
    fs::remove_dir_all(dir).unwrap();
}
