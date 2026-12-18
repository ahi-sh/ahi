"""Compare request costs under scripted replies. No model chooses tools here."""

import argparse
import json
import re
import shutil
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread

PROMPT = "Report the station codes following [station] in records/1.ini to 4.ini."
TOOLS = frozenset({"read_file", "read_files", "search_files"})
GUIDED_TOOLS = TOOLS | {
    "find_files", "inspect_repo", "inspect_source", "inspect_hardware",
    "inspect_signal", "list_dir", "run_command", "read_pdf", "git_inspect",
    "edit_files", "workspace_checkpoint", "preview_replacement", "apply_replacement",
}
CODES = ["CT42", "GA57", "NV81", "WA19"]
Call = tuple[str, dict]


def write_legacy_policy(
    work: Path, allowed: frozenset[str], commands: tuple[list[str], ...]
) -> None:
    (work / "ahi.tools.yaml").write_text(
        "version: 1\ndefault: deny\nrules:\n"
        + "".join(
            f"- id: {tool}\n  action: tool_call\n"
            f"  match: {{tool: {tool}, path: records}}\n  effect: approve\n"
            for tool in sorted(allowed - {"run_command"})
        )
        + "".join(
            f"- id: command-{index}\n  action: command\n"
            f"  match: {{argv: {json.dumps(argv)}, path: records}}\n  effect: approve\n"
            for index, argv in enumerate(commands)
        )
    )


def verify(
    binary: Path,
    root: Path,
    rounds: list[list[Call]],
    *,
    allowed: frozenset[str] = TOOLS,
    mode: str | None = None,
    expected_noise: int | None = None,
    expect_clipped: bool = False,
    drop_prior_hints: bool = False,
    denied: bool = False,
    commands: tuple[list[str], ...] = (),
    expected_paths: list[str] | None = None,
    repeated_rounds: tuple[int, ...] = (),
    request_limit: int | None = None,
) -> int:
    """Execute one read plan and recover the answer from the final request."""
    bodies: list[bytes] = []
    state, work = root / "state", root / "work"
    if mode:
        example = Path(__file__).resolve().parents[4] / "examples/modes/retrieval.yaml"
        policy = example.read_text().replace("default_mode: locate", f"default_mode: {mode}")
        (work / "ahi.modes.yaml").write_text(policy)
    else:
        write_legacy_policy(work, allowed, commands)

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args: object) -> None:
            pass

        def do_POST(self) -> None:
            index = len(bodies)
            bodies.append(self.rfile.read(int(self.headers["Content-Length"])))
            if index < len(rounds):
                calls = [
                    {
                        "id": f"call-{index}-{number}",
                        "index": number,
                        "type": "function",
                        "function": {"name": tool, "arguments": json.dumps(arguments)},
                    }
                    for number, (tool, arguments) in enumerate(rounds[index])
                ]
                delta, reason = {"tool_calls": calls}, "tool_calls"
            else:
                messages = json.loads(bodies[-1])["messages"]
                evidence = "\n".join(
                    m["content"] for m in messages if m["role"] == "tool"
                )
                codes = re.findall(r"code=([A-Z0-9]+)", evidence)
                if repeated_rounds:
                    codes = list(dict.fromkeys(codes))
                delta, reason = {"content": ", ".join(codes) or "No codes"}, "stop"
            choice = {"index": 0, "delta": delta, "finish_reason": reason}
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            data = json.dumps({"choices": [choice]})
            self.wfile.write(f"data: {data}\n\ndata: [DONE]\n\n".encode())

    with HTTPServer(("127.0.0.1", 0), Provider) as server:
        provider = {
            "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
            "apiKey": "gateway",
            "api": "openai-completions",
            "models": [{"id": "fixture"}],
        }
        if request_limit:
            provider["models"][0]["inputLimits"] = {"maxRequestBytes": request_limit}
        registry = {"providers": {"eval": provider}}
        (state / "models.json").write_text(json.dumps(registry))
        worker = Thread(target=server.serve_forever, args=(0.05,))
        worker.start()
        try:
            process = subprocess.run(
                [
                    binary, "--state-dir", state, "exec", "--model", "eval/fixture",
                    "--format", "json", "-p", PROMPT,
                ],
                cwd=work,
                env={"HOME": str(root), "PATH": "/usr/bin:/bin"},
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=15,
            )
        finally:
            server.shutdown()
            worker.join()

    assert process.returncode == 0, process.stderr
    document = json.loads(process.stdout)
    assert len(bodies) == len(rounds) + 1, document
    executed = [
        args["argv"] for batch in rounds for name, args in batch if name == "run_command"
    ]
    assert document["effects"] == ("some" if executed else "none"), document
    assert [entry["argv"] for entry in document["ledger"]] == executed
    tools = document["tools"]
    assert tools["rounds"] == len(rounds) and tools["errors"] == 0, tools
    assert tools["calls"] == sum(map(len, rounds)), tools
    assert tools["denied"] == int(denied), tools
    assert document["text"] == ("No codes" if denied or expect_clipped else ", ".join(CODES)), document
    marker = "[Repeated retrieval:"
    prefix = []
    for index, body in enumerate(bodies):
        request = json.loads(body)
        notices = [m for m in request["messages"] if marker in (m.get("content") or "")]
        assert request["tools"] == json.loads(bodies[0])["tools"]
        if drop_prior_hints and index == len(rounds):
            for message in prefix:
                if message["role"] == "tool":
                    message["content"] = message["content"].split("\n" + marker)[0]
            assert not notices
        assert request["messages"][:len(prefix)] == prefix, f"prefix changed at {index}"
        prefix = request["messages"]
        if not (drop_prior_hints and index == len(rounds)):
            assert len(notices) == sum(r <= index for r in repeated_rounds), (index, notices)
        if index in repeated_rounds:
            assert notices[-1] == request["messages"][-1]
        schemas = {t["function"]["name"] for t in request["tools"]}
        assert schemas == allowed - {"read_files"}, schemas
        system = request["messages"][0]
        assert system["role"] == "system"
        mentioned = set(re.findall(r"\b\w+\b", system["content"]))
        mismatch = (mentioned & GUIDED_TOOLS) ^ schemas
        assert not mismatch, f"prompt and schemas disagree on {sorted(mismatch)}"
        assert any(
            m["role"] == "user" and PROMPT in m["content"] for m in request["messages"]
        )
        assert b"code=PRIVATE" not in body
    recording = state / "sessions" / (document["session"] + ".jsonl")
    assert marker not in recording.read_text()
    results = [
        message["content"] for message in json.loads(bodies[-1])["messages"]
        if message["role"] == "tool"
    ]
    if expect_clipped:
        assert any("..." in result for result in results)
    assert all("next offset=" not in result for result in results)
    if rounds[0][0][1].get("path") == "records/long.txt":
        assert results[0].startswith("[lines 1-250 of 600]")
        assert results[1].startswith("[lines 251-500 of 600]")
        assert ["search_files" in result for result in results[:3]] == [
            False, "search_files" in allowed, False
        ]
    if expected_noise is not None:
        assert sum(result.count("unused") for result in results) == expected_noise
    if expected_paths is not None:
        discovery, = [
            m["content"] for m in json.loads(bodies[1])["messages"] if m["role"] == "tool"
        ]
        assert sorted(re.findall(r"\b\d+\.ini\b", discovery)) == expected_paths, discovery
    size = sum(map(len, bodies))
    print(f'{tools["calls"]} calls, {len(bodies)} requests, {size} body bytes')
    return len(bodies[-1])


def station_fixture(root: Path) -> tuple[list[dict], dict]:
    (root / "state").mkdir()
    work = root / "work"
    (work / "records").mkdir(parents=True)
    (work / "private.ini").write_text("[station]\ncode=PRIVATE\n")
    files = []
    for number, code in enumerate(CODES, 1):
        path = f"records/{number}.ini"
        (work / path).write_text("#" * 1024 + f"\n\n[station]\ncode={code}\n")
        files.append({"path": path})
    search = {
        "path": "records", "pattern": "[station]", "literal": True, "context_lines": 1,
    }
    return files, search


def compare_modes(binary: Path, root: Path) -> None:
    """Hold reads fixed across modes, then vary the selectivity of search."""
    files, arguments = station_fixture(root)
    records = root / "work/records"
    reads = [("read_file", file) for file in files]
    search = ("search_files", arguments)
    scoped = ("search_files", {**arguments, "glob": "*.ini"})
    wider = ("search_files", {**scoped[1], "context_lines": 2})
    modes = {
        "known": frozenset({"read_file"}),
        "locate": frozenset({"read_file", "search_files"}),
        "explore": frozenset({"read_file", "search_files", "find_files", "list_dir"}),
    }
    for mode, allowed in modes.items():
        print(mode, "grouped reads", end="    ", flush=True)
        verify(binary, root, [reads], mode=mode, allowed=allowed)
        print(mode, "outside scope", end="    ", flush=True)
        verify(binary, root, [[("read_file", {"path": "private.ini"})]],
               mode=mode, allowed=allowed, denied=True)
    print("known search denied", end="    ", flush=True)
    verify(binary, root, [[search]], mode="known", allowed=modes["known"], denied=True)
    for matches in (0, 8, 32):
        (records / "notes.txt").write_text(("#" * 256 + "\n[station]\nunused\n") * matches)
        for label, batch, noise in (
            ("grouped reads", reads, 0),
            ("search", [search], matches),
            ("glob search", [scoped], 0),
            ("glob search with two context lines", [wider], 0),
        ):
            print(f"locate {matches} extra matches {label}", end="    ", flush=True)
            verify(binary, root, [batch], mode="locate", allowed=modes["locate"],
                   expected_noise=noise)

    print("out-of-scope extraction denied", end="    ", flush=True)
    verify(binary, root, [[("search_files", {"pattern": "code", "extract": "code=.+", "path": "."})]],
           mode="locate", allowed=modes["locate"], denied=True)
    for number, code in enumerate(CODES, 1):
        (records / f"{number}.ini").write_text(
            ("[station]\nunused\n" * 120) + "[station]\n" + "x" * 4096 + f" code={code}\n"
        )
    for label, extra in (
        ("display only", {"limit": 500}),
        ("local extraction", {"extract": "code=[A-Z0-9]+", "limit": 4}),
    ):
        print(label, end="    ", flush=True)
        call = ("search_files", {**scoped[1], **extra})
        verify(binary, root, [[call]], mode="locate", allowed=modes["locate"],
               expect_clipped="extract" not in extra,
               expected_noise=0 if "extract" in extra else 480)


def compare(binary: Path, root: Path, compare_commands: bool) -> None:
    """Keep the operator prompt, available tools and files fixed across plans."""
    files, search = station_fixture(root)
    work = root / "work"
    reads = [("read_file", file) for file in files]
    plans = {
        "serial read_file": [[read] for read in reads],
        "grouped read_file": [reads],
        "search_files with context": [[("search_files", search)]],
    }
    print(__doc__)
    for strategy, rounds in plans.items():
        print(strategy, end="    ", flush=True)
        verify(binary, root, rounds)
    print("repeated evidence across tools", end="    ", flush=True)
    nearby = [("read_file", {**file, "offset": 3, "limit": 2}) for file in files]
    repeated = [[("search_files", search)], nearby, reads, [("search_files", search)]]
    size = verify(binary, root, repeated, repeated_rounds=(2, 4))
    print("omit advisory to fit request", end="    ", flush=True)
    smaller = verify(binary, root, repeated, repeated_rounds=(2,), request_limit=size - 1)
    print("omit prior hint only under pressure", end="    ", flush=True)
    verify(binary, root, repeated, repeated_rounds=(2,), request_limit=smaller - 1,
           drop_prior_hints=True)
    print("unadvertised read_files denied", end="    ", flush=True)
    verify(binary, root, [[("read_files", {"files": files})]], denied=True)
    print("private read denied", end="    ", flush=True)
    verify(binary, root, [[("read_file", {"path": "private.ini"})]], denied=True)
    print("read_file only policy", end="    ", flush=True)
    verify(binary, root, [reads], allowed=frozenset({"read_file"}))
    (work / "records/long.txt").write_text("sample\n" * 600)
    pages = [
        [("read_file", {"path": "records/long.txt", "offset": offset})]
        for offset in (1, 251, 501)
    ]
    for allowed in (TOOLS, frozenset({"read_file"})):
        print("consecutive pages", sorted(allowed), end="    ", flush=True)
        verify(binary, root, [*pages, reads], allowed=allowed)

    if compare_commands:
        programs = {}
        for name in ("rg", "fd", "sed"):
            program = shutil.which(name)
            if not program or not Path(program).is_absolute():
                raise SystemExit(f"An absolute path to {name} is required on PATH")
            programs[name] = program
        names = [Path(file["path"]).name for file in files]
        commands = (
            [programs["rg"], "--no-config", "--sort", "path", "-F", "-A1", "[station]", "."],
            [programs["sed"], "-n", "-e", r"/^\[station\]$/{",
             "-e", "n", "-e", "p", "-e", "}", *names],
            [programs["fd"], "--glob", "*.ini", "."],
        )
        grep, extract, locate = [
            ("run_command", {"path": "records", "argv": argv}) for argv in commands
        ]
        find = ("find_files", {"path": "records", "pattern": "*.ini"})
        print("Same policy with explicit command grants")
        for strategy, rounds in {
            "search_files with context": [[("search_files", search)]],
            "rg with context": [[grep]],
            "sed with known files": [[extract]],
            "find_files then grouped reads": [[find], reads],
            "fd then sed": [[locate], [extract]],
        }.items():
            print(strategy, end="    ", flush=True)
            verify(
                binary, root, rounds,
                allowed=TOOLS | {"find_files", "run_command"}, commands=commands,
                expected_paths=names if rounds[0] in ([find], [locate]) else None,
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--compare-commands", action="store_true",
                        help="Also run installed rg, fd and sed on disposable files")
    parser.add_argument("--compare-modes", action="store_true",
                        help="Also compare the named retrieval modes and search noise")
    options = parser.parse_args()
    binary = options.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory() as directory:
        compare(binary, Path(directory), options.compare_commands)
    if options.compare_modes:
        with tempfile.TemporaryDirectory() as directory:
            compare_modes(binary, Path(directory))
