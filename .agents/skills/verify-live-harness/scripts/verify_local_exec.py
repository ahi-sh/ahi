"""Verify local headless execution and replay without a session service on POSIX."""

import argparse
import hashlib
import json
import select
import socket
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread


def verify(binary: Path, root: Path) -> None:
    state, work = root / "state", root / "work"
    (state / "run").mkdir(parents=True)
    work.mkdir()
    prompt, policy, result = root / "prompt", root / "policy.yaml", root / "result"
    prompt.write_text("Read both records and apply permitted edits.")
    policy.write_text("""version: 1
default: deny
rules:
- {id: read, action: tool_call, match: {tool: read_file}, effect: approve}
- {id: update, action: file_write, match: {tool: edit_file, path: record}, effect: approve}
- {id: protect, action: file_write, match: {tool: edit_file, path: sealed}, effect: deny}
- {id: review, action: file_write, match: {tool: edit_file, path: review}, effect: approve, ask: true}
""")
    for name in ("record", "sealed", "review"):
        (work / name).write_text(f"{name} original\n")

    calls = []
    for tool, name in (
        ("read_file", "record"), ("read_file", "sealed"),
        ("edit_file", "record"), ("edit_file", "sealed"), ("edit_file", "review"),
    ):
        arguments = {"path": name}
        if tool == "edit_file":
            arguments.update(old="original", new="original updated")
        calls.append({
            "index": len(calls), "id": f"{tool}-{name}", "type": "function",
            "function": {"name": tool, "arguments": json.dumps(arguments)},
        })
    requests = []
    dispatch_records = []

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            transcript, = (state / "sessions").glob("*.jsonl")
            dispatch_records.append(json.loads(transcript.read_bytes().splitlines()[-1]))
            body = self.rfile.read(int(self.headers["Content-Length"]))
            requests.append(json.loads(body))
            if len(requests) == 1:
                delta, reason = {"tool_calls": calls}, "tool_calls"
            else:
                delta, reason = {"content": "Complete."}, "stop"
            choice = {"index": 0, "delta": delta, "finish_reason": reason}
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            stream = json.dumps({"choices": [choice]})
            self.wfile.write(f"data: {stream}\n\ndata: [DONE]\n\n".encode())

    with socket.socket(socket.AF_UNIX) as listener, HTTPServer(
        ("127.0.0.1", 0), Provider
    ) as server:
        listener.bind(str(state / "run/serve.sock"))
        listener.listen()
        provider = {
            "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
            "apiKey": "gateway", "api": "openai-completions",
            "models": [{"id": "fixture"}],
        }
        (state / "models.json").write_text(json.dumps({"providers": {"eval": provider}}))

        def run(*arguments):
            try:
                process = subprocess.run(
                    [binary, "--state-dir", state, *arguments],
                    cwd=work, env={"HOME": str(root), "PATH": "/usr/bin:/bin"},
                    stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=12,
                )
            finally:
                assert not select.select([listener], [], [], 0)[0], "contacted serve.sock"
            assert process.returncode == 0, process.stderr
            return process.stdout

        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            execution = [
                "exec", "--headless", "--model", "eval/fixture", "--workdir", work,
                "--run-id", "local-1", "--tools", policy, "--prompt-file", prompt,
                "--result-file", result, "--format", "json",
            ]
            document = json.loads(run(*execution))
            assert json.loads(result.read_text()) == document
            assert document["run_id"] == "local-1" and document["status"] == "ok"
            assert document["text"] == "Complete." and document["effects"] == "some"
            tools = document["tools"]
            assert tools["calls"] == 5 and tools["rounds"] == 1 and tools["errors"] == 0
            assert tools["denied"] == 2 and tools["ask_denied"] == 1
            change, = document["ledger"]
            assert change["tool"] == "edit_file" and change["path"] == "record"
            assert change["before"] == hashlib.sha256(b"record original\n").hexdigest()
            assert change["after"] == hashlib.sha256(b"record original updated\n").hexdigest()
            assert (work / "record").read_bytes() == b"record original updated\n"

            assert len(requests) == 2
            replies = [m for m in requests[1]["messages"] if m["role"] == "tool"]
            assert [m["tool_call_id"] for m in replies] == [c["id"] for c in calls]
            assert "record original" in replies[0]["content"]
            assert "updated" not in replies[0]["content"]
            assert "sealed original" in replies[1]["content"]
            assert "denied by rule protect" in replies[3]["content"]
            assert "no operator is attending" in replies[4]["content"]

            identifier = document["session"]
            transcript = state / "sessions" / f"{identifier}.jsonl"
            snapshot = transcript.read_bytes()
            history = run("session", "show", identifier, "--json")
            entries = [json.loads(line) for line in history.splitlines()]
            assert entries[-1]["type"] == "turn" and entries[-1]["result"] == document
            attempts = [e for e in entries if e["type"] == "provider_attempt"]
            assert [e["attempt"] for e in attempts] == [1, 2]
            assert all(e["run_id"] == document["run_id"] for e in attempts)
            assert [e["seq"] for e in dispatch_records] == [e["seq"] for e in attempts]
            proposal, = [e for e in entries if e.get("calls")]
            outcomes = [e for e in entries if e.get("role") == "tool"]
            assert attempts[0]["seq"] < proposal["seq"] < outcomes[0]["seq"]
            assert outcomes[-1]["seq"] < attempts[1]["seq"] < entries[-1]["seq"]
            assert [e["exit_code"] for e in outcomes] == [0, 0, 0, 126, 126]
            assert [e["result"]["content"] for e in outcomes] == [m["content"] for m in replies]

            result.unlink()
            assert json.loads(run(*execution, "--session", identifier)) == document
            assert json.loads(result.read_text()) == document
            assert transcript.read_bytes() == snapshot
            assert len(requests) == 2
            assert (work / "record").read_bytes() == b"record original updated\n"
            for name in ("sealed", "review"):
                assert (work / name).read_bytes() == f"{name} original\n".encode()
        finally:
            server.shutdown()
            thread.join()

    print("PASS local headless read, edit, denial, unattended approval and exact replay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        verify(binary, Path(directory))
