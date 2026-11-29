use super::*;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::process::Child;

struct LoopbackSsh {
    child: Child,
    port: u16,
    user: String,
}

impl Drop for LoopbackSsh {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn openssh_directory(path: &Path) -> String {
    let raw = path.to_str().unwrap();
    format!("\"{}\"", raw.replace('\\', "\\\\").replace('"', "\\\""))
}

impl LoopbackSsh {
    fn start(root: &Path) -> Self {
        fs::create_dir(root).unwrap();
        for name in ["server", "client"] {
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(root.join(name))
                .status()
                .unwrap();
            assert!(status.success(), "cannot create disposable key for {name}");
        }
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let user_output = Command::new("id").arg("-un").output().unwrap();
        assert!(user_output.status.success());
        let user = out(&user_output).trim_end().to_string();
        let server_configuration = root.join("sshd_config");
        fs::write(&server_configuration, format!(
            "ListenAddress 127.0.0.1\nPort {port}\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nAllowTcpForwarding no\nPermitTTY no\n",
            openssh_directory(&root.join("server")), openssh_directory(&root.join("pid")),
            openssh_directory(&root.join("client.pub")),
        )).unwrap();
        let host_key = fs::read_to_string(root.join("server.pub")).unwrap();
        let known_hosts = root.join("known_hosts");
        fs::write(&known_hosts, format!("[127.0.0.1]:{port} {host_key}")).unwrap();
        let configuration = root.join("ssh_config");
        fs::write(&configuration, format!(
            "Host *\n  IdentityFile {}\n  UserKnownHostsFile {}\n  IdentitiesOnly yes\n  StrictHostKeyChecking yes\n  BatchMode yes\n  ConnectTimeout 2\n",
            openssh_directory(&root.join("client")), openssh_directory(&known_hosts),
        )).unwrap();
        let daemon = ["/usr/sbin/sshd", "/usr/local/sbin/sshd"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .expect("OpenSSH server required");
        let log = root.join("sshd.log");
        let child = Command::new(daemon)
            .args(["-D", "-e", "-f"])
            .arg(server_configuration)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut server = Self { child, port, user };
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                server.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "{}",
                fs::read_to_string(&log).unwrap()
            );
            thread::sleep(Duration::from_millis(15));
        }
        let client_bin = root.join("bin");
        fs::create_dir(&client_bin).unwrap();
        let config_arg = shlex::try_quote(configuration.to_str().unwrap()).unwrap();
        executable(
            &client_bin.join("ssh"),
            &format!("#!/bin/sh\nexec /usr/bin/ssh -F {config_arg} \"$@\"\n"),
        );
        server
    }
}

fn run_session(dir: &Path, client: &Path, policy: &Path) -> Output {
    command_session(dir, client, policy).output().unwrap()
}

fn command_session(dir: &Path, client: &Path, policy: &Path) -> Command {
    let mut path = vec![client.join("bin")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut command = ahi(dir);
    command
        .env_remove("AHI_COMMAND_DIAGNOSTIC_LOGS")
        .env("PATH", std::env::join_paths(path).unwrap())
        .args([
            "exec",
            "--model",
            "local/vendor/model",
            "--standalone",
            "-p",
            "exercise command targets",
            "--tools",
        ])
        .arg(policy)
        .arg("--format")
        .arg("json");
    command
}

#[test]
#[ignore = "requires a local OpenSSH client and server with public-key authentication"]
fn command_target_bounds_remote_execution_and_preserves_argv() {
    let arguments = ["space separated", "it's quoted", "USD $4", "", "café"];
    let mut argv = vec!["./report_arguments.sh"];
    argv.extend(arguments);
    let (url, gateway) = loopback(tool_round(
        &[
            (
                "remote",
                "run_command",
                json!({"target":"board","path":"nested dir","argv":argv}),
            ),
            (
                "other",
                "run_command",
                json!({"target":"other","path":"nested dir","argv":argv}),
            ),
            (
                "cross-remote",
                "run_command",
                json!({"target":"board","argv":["pwd"]}),
            ),
            ("cross-local", "run_command", json!({"argv":argv})),
            (
                "denied-command",
                "run_command",
                json!({"target":"board","argv":["touch","forbidden"]}),
            ),
            ("local", "run_command", json!({"argv":["pwd"]})),
        ],
        "done",
    ));
    let dir = fixture(&url).canonicalize().unwrap();
    let private = tempfile::tempdir().unwrap();
    let client = private.path().canonicalize().unwrap().join("operator");
    let server = LoopbackSsh::start(&client);
    let remote = private
        .path()
        .canonicalize()
        .unwrap()
        .join("board user's checkout");
    let other = private
        .path()
        .canonicalize()
        .unwrap()
        .join("other checkout");
    let work = dir.join("work");
    let script =
        "#!/bin/sh\npwd -P\nprintf 'argument=<%s>\\n' \"$@\"\nprintf 'executed\\n' >> calls\n";
    for checkout in [&remote, &other] {
        fs::create_dir_all(checkout.join("nested dir")).unwrap();
        executable(&checkout.join("nested dir/report_arguments.sh"), script);
    }
    executable(&work.join("report_arguments.sh"), script);
    let target = |path: &Path| json!({"host":"127.0.0.1","port":server.port,"user":server.user,"directory":path});
    fs::write(
        dir.join("state/ssh-targets.json"),
        json!({"board":target(&remote),"other":target(&other)}).to_string(),
    )
    .unwrap();
    let policy = dir.join("ops/commands.yaml");
    fs::write(&policy,"version: 1\nrules:\n  - {id: remote, action: command, match: {ssh_target: board, argv: ['./report_arguments.sh']}, effect: approve}\n  - {id: local, action: command, match: {argv: [pwd]}, effect: approve}\n").unwrap();
    let result = run_session(&dir, &client, &policy);
    assert_eq!(code(&result), 0, "{}", err(&result));
    let requests = gateway.join().unwrap();
    let request_body = |request: &str| {
        serde_json::from_str::<Value>(request.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let first = request_body(&requests[0]);
    let tool = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "run_command")
        .unwrap();
    let schema = &tool["function"]["parameters"];
    assert_eq!(schema["properties"]["target"]["type"], "string", "{schema}");
    assert_eq!(schema["properties"]["target"]["enum"], json!(["board"]));
    assert!(!schema["required"]
        .as_array()
        .is_some_and(|keys| keys.contains(&json!("target"))));
    let wire = request_body(&requests[1]);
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
    let remote_cwd = remote.join("nested dir");
    let expected: Vec<_> = std::iter::once(remote_cwd.display().to_string())
        .chain(arguments.iter().map(|arg| format!("argument=<{arg}>")))
        .collect();
    assert!(
        content("remote").contains(&expected.join("\n")),
        "{}",
        content("remote")
    );
    assert!(
        content("local").contains(work.to_str().unwrap()),
        "{}",
        content("local")
    );
    let document: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(document["tools"]["denied"], 3, "{document}");
    assert_eq!(document["tools"]["errors"], 1, "{document}");
    assert!(
        content("other").contains("no policy-approved saved SSH target"),
        "{}",
        content("other")
    );
    for id in ["other", "cross-remote", "cross-local", "denied-command"] {
        assert!(!content(id).starts_with("exit 0"), "{id}: {}", content(id));
    }
    assert_eq!(
        fs::read_to_string(remote_cwd.join("calls")).unwrap(),
        "executed\n"
    );
    assert!(!other.join("nested dir/calls").exists());
    assert!(
        !work.join("calls").exists()
            && !work.join("forbidden").exists()
            && !remote.join("forbidden").exists()
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires a local OpenSSH server, Git and Clang with an ARM target"]
fn command_target_inspects_the_compiled_header_in_its_checkout() {
    let private = tempfile::tempdir().unwrap();
    let root = private.path().canonicalize().unwrap();
    let client = root.join("operator");
    let server = LoopbackSsh::start(&client);
    let checkout = root.join("embedded checkout");
    fs::create_dir_all(checkout.join("native")).unwrap();
    fs::create_dir_all(checkout.join("embedded")).unwrap();
    let source = "main.c";
    fs::write(checkout.join("native/platform.h"), "#define PLATFORM 1\n").unwrap();
    fs::write(checkout.join("embedded/platform.h"), "#define PLATFORM 2\n").unwrap();
    fs::write(checkout.join(source), "#include \"platform.h\"\n_Static_assert(PLATFORM == 2, \"incorrect target header\");\nint platform(void) { return PLATFORM; }\n").unwrap();
    let repo = git2::Repository::init(&checkout).unwrap();
    let mut index = repo.index().unwrap();
    for name in [source, "embedded/platform.h", "native/platform.h"] {
        index.add_path(Path::new(name)).unwrap();
    }
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let author = git2::Signature::now("Fixture Operator", "operator@example.invalid").unwrap();
    let revision = repo
        .commit(
            Some("HEAD"),
            &author,
            &author,
            "Remote build fixture",
            &tree,
            &[],
        )
        .unwrap()
        .to_string();
    let embedded_arguments = [
        "clang",
        "--target=arm-none-eabi",
        "-ffreestanding",
        "-nostdinc",
        "-I",
        "embedded",
        "-H",
        "-MMD",
        "-MF",
        "embedded.d",
        "-c",
        source,
        "-o",
        "embedded.o",
    ];
    let database = json!([
        {"directory":checkout,"file":source,"output":"native.o","arguments":["clang","-Inative","-c",source,"-o","native.o"]},
        {"directory":checkout,"file":source,"output":"embedded.o","arguments":embedded_arguments}
    ]);
    fs::write(checkout.join("compile_commands.json"), database.to_string()).unwrap();
    let embedded_command = shlex::try_join(embedded_arguments).unwrap();
    executable(
        &checkout.join("compile_embedded.sh"),
        &format!(
            "#!/bin/sh\nset -eu\ngit rev-parse --verify HEAD > revision.txt\nclang --version > compiler.txt\n{embedded_command} 2> embedded.trace\n"
        ),
    );
    let query = json!({"language":"c","source":source,"select":"embedded.o","header":"platform.h","dependency_file":"embedded.d","include_trace_file":"embedded.trace","revision_file":"revision.txt","tool_version_file":"compiler.txt"});
    let remote_state = root.join("remote-state");
    let operator_arguments = [
        env!("CARGO_BIN_EXE_ahi"),
        "--state-dir",
        remote_state.to_str().unwrap(),
        "tools",
        "inspect-build-context",
    ];
    let mut inspect_arguments = json!(operator_arguments);
    inspect_arguments
        .as_array_mut()
        .unwrap()
        .push(json!(query.to_string()));
    let (url, gateway) = loopback(tool_round(
        &[
            (
                "compile",
                "run_command",
                json!({"target":"board","argv":["./compile_embedded.sh"]}),
            ),
            (
                "inspect",
                "run_command",
                json!({"target":"board","argv":inspect_arguments}),
            ),
        ],
        "done",
    ));
    let dir = fixture(&url).canonicalize().unwrap();
    let work = dir.join("work");
    fs::write(work.join("platform.h"), "#error local checkout\n").unwrap();
    fs::write(dir.join("state/ssh-targets.json"),json!({"board":{"host":"127.0.0.1","port":server.port,"user":server.user,"directory":checkout}}).to_string()).unwrap();
    let policy = dir.join("ops/commands.yaml");
    fs::write(&policy,json!({"version":1,"rules":[
        {"id":"compile","action":"command","match":{"ssh_target":"board","argv":["./compile_embedded.sh"]},"effect":"approve"},
        {"id":"inspect","action":"command","match":{"ssh_target":"board","argv":operator_arguments},"effect":"approve"}
    ]}).to_string()).unwrap();
    let output = run_session(&dir, &client, &policy);
    assert_eq!(code(&output), 0, "{}", err(&output));
    let requests = gateway.join().unwrap();
    let body: Value = serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let replies = body["messages"].as_array().unwrap();
    let reply = |id: &str| {
        replies.iter().find(|m| m["tool_call_id"] == id).unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert!(
        reply("compile").starts_with("exit 0"),
        "{}",
        reply("compile")
    );
    let inspection_output = reply("inspect")
        .strip_prefix("exit 0\n--- stdout\n")
        .unwrap_or_else(|| panic!("{}", reply("inspect")));
    let evidence: Value = serde_json::from_str(inspection_output).unwrap();
    assert_eq!(evidence["inspection_directory"], json!(checkout));
    assert_eq!(evidence["captured_revision"], revision);
    assert_eq!(evidence["checkout_revision_at_inspection"], revision);
    assert_eq!(
        evidence["tool_version"],
        fs::read_to_string(checkout.join("compiler.txt"))
            .unwrap()
            .lines()
            .next()
            .unwrap()
    );
    let context = &evidence["context"];
    assert_eq!(context["working_directory"], json!(checkout));
    assert_eq!(context["compiler"], "clang");
    assert_eq!(context["target"], "arm-none-eabi");
    assert_eq!(context["compile_argv"], json!(embedded_arguments));
    assert_eq!(
        context["resolved_direct_header"],
        json!(checkout.join("embedded/platform.h"))
    );
    assert_eq!(
        context["matching_compiled_header"],
        context["resolved_direct_header"]
    );
    assert_eq!(context["dependency_evidence"], "embedded.d");
    assert_eq!(context["direct_include_evidence"], "embedded.trace");
    assert!(fs::read_to_string(checkout.join("embedded.trace"))
        .unwrap()
        .lines()
        .any(|line| line == ". embedded/platform.h"));
    assert!(fs::read_to_string(checkout.join("embedded.d"))
        .unwrap()
        .contains("embedded/platform.h"));
    assert!(fs::metadata(checkout.join("embedded.o")).unwrap().len() > 0);
    assert!(!work.join("embedded.o").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn command_target_rejects_invalid_registries_before_model_contact() {
    let (url, gateway) = loopback(vec![stream(STREAM)]);
    let dir = fixture(&url);
    let path = dir.join("state/ssh-targets.json");
    let policy = dir.join("ops/commands.yaml");
    fs::write(&policy, "version: 1\nrules:\n  - {id: board, action: command, match: {ssh_target: board, argv: [pwd]}, effect: approve}\n").unwrap();
    let run = |prompt| exec(&dir, &["-p", prompt, "--tools", policy.to_str().unwrap()]);
    let target = json!({"user":"operator","host":"127.0.0.1","port":2222,"directory":"/checkout"});
    let rejects = |contents: String, case: &str| {
        fs::write(&path, contents).unwrap();
        let output = run("invalid registry");
        assert_ne!(code(&output), 0, "{case}: {}", out(&output));
        assert!(
            err(&output).contains("invalid ssh-targets.json"),
            "{case}: {}",
            err(&output)
        );
    };
    for (field, value) in [
        ("port", json!(0)),
        ("port", json!(65536)),
        ("port", json!("2222")),
        ("host", json!("-bad")),
        ("host", json!("user@127.0.0.1")),
        ("directory", json!("relative/checkout")),
        ("directory", json!("/checkout/../other")),
        ("hostname", json!("127.0.0.1")),
    ] {
        let mut entry = target.clone();
        entry[field] = value;
        rejects(json!({"board":entry}).to_string(), &entry.to_string());
    }
    rejects(
        format!(r#"{{"board":{target},"board":{target}}}"#),
        "duplicate target",
    );
    fs::write(&path, json!({"board":target}).to_string()).unwrap();
    let control = run("valid registry");
    assert_eq!(code(&control), 0, "{}", err(&control));
    let requests = gateway.join().unwrap();
    let request: Value =
        serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"],
        "valid registry"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[path = "ssh_diagnostics.rs"]
mod diagnostics;
