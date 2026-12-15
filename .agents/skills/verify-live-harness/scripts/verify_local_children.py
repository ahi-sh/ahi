"""Check local child admission, cancellation and interruption with disposable state."""

import argparse
import json
import signal
import subprocess
import tempfile
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Event, Thread


def verify(binary: Path, root: Path, case: str) -> None:
    state, work = root / "state", root / "work"
    state.mkdir()
    work.mkdir()
    policy = work / "ahi.tools.yaml"
    policy.write_text("""version: 1
rules:
- {id: child, action: delegate, match: {local_profile: workspace}, effect: approve}
- {id: wait, action: command, match: {argv: [sleep, '15']}, effect: approve}
- {id: review, action: file_write, match: {tool: edit_file, path: record}, effect: approve, ask: true}
""")
    target = work / "record"
    target.write_text("unmodified")
    requests = []
    child_id = None
    entered, release = Event(), Event()

    def call(tool, arguments):
        function = {"name": tool, "arguments": json.dumps(arguments)}
        return {"tool_calls": [{"index": 0, "id": "call-1", "type": "function", "function": function}]}

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            if len(requests) == 1:
                if case == "revoke":
                    policy.write_text("version: 1\nrules: []\n")
                delta = call("delegate", {"local_profile": "workspace", "prompt": "Child request"})
            elif case == "follow":
                if len(requests) == 4:
                    delta = call("delegate", {"local_profile": "workspace", "prompt": "Follow up", "task": child_id})
                else:
                    delta = {"content": f"Response {len(requests)}"}
            elif case != "revoke" and len(requests) == 2:
                if case == "interrupt":
                    entered.set()
                    release.wait(timeout=15)
                    return
                if case == "cancel":
                    delta = call("run_command", {"argv": ["sleep", "15"]})
                else:
                    delta = call("edit_file", {"path": "record", "old": "unmodified", "new": "changed"})
            else:
                delta = {"content": "Finished"}
            reason = "tool_calls" if "tool_calls" in delta else "stop"
            choice = {"index": 0, "delta": delta, "finish_reason": reason}
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            stream = json.dumps({"choices": [choice]})
            self.wfile.write(f"data: {stream}\n\ndata: [DONE]\n\n".encode())

    environment = {"HOME": str(root), "PATH": "/usr/bin:/bin"}
    command = [binary, "--state-dir", state, "exec", "--model", "eval/fixture",
               "--format", "json", "--run-id", "parent", "-p", "Delegate"]
    options = dict(cwd=work, env=environment, stdin=subprocess.DEVNULL,
                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    with HTTPServer(("127.0.0.1", 0), Provider) as server:
        provider = {"baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
                    "apiKey": "gateway", "api": "openai-completions", "models": [{"id": "fixture"}]}
        (state / "models.json").write_text(json.dumps({"providers": {"eval": provider}}))
        thread = Thread(target=server.serve_forever)
        thread.start()
        process = subprocess.Popen(command, **options)
        try:
            sessions = state / "sessions"
            if case == "interrupt":
                assert entered.wait(timeout=10), "child never contacted the provider"
                process.kill()
            if case == "cancel":
                deadline = time.monotonic() + 8
                while not any(b'command_started' in path.read_bytes() for path in sessions.glob("*.jsonl")):
                    assert process.poll() is None and time.monotonic() < deadline, "child command did not start"
                    time.sleep(0.02)
                process.send_signal(signal.SIGINT)
            output, errors = process.communicate(timeout=8)
            release.set()
            assert target.read_text() == "unmodified"
            histories = [[json.loads(line) for line in path.read_bytes().splitlines()]
                         for path in sessions.glob("*.jsonl")]
            parent, = [rows for rows in histories if "parent_session" not in rows[0]]
            if case == "revoke":
                assert process.returncode == 0 and len(histories) == 1 and len(requests) == 2, errors
                assert "parent policy changed" in requests[-1]["messages"][-1]["content"]
            else:
                child, = [rows for rows in histories if "parent_session" in rows[0]]
                assert child[0]["parent_session"] == parent[0]["id"] and child[0]["parent_run"] == "parent"
                tasks = [row for row in parent if row["type"] == "child_task"]
                assert tasks[0]["status"] == "submitted" and tasks[0]["child_session"] == child[0]["id"]
                attempt = next(row for row in child if row["type"] == "provider_attempt")
                assert tasks[0]["child_run"] == attempt["run_id"]
                assert all(tool["function"]["name"] != "delegate" for tool in requests[1]["tools"])
                if case == "follow":
                    child_id = child[0]["id"]
                    assert process.returncode == 0 and len(requests) == 3, (output, errors)
                    assert tasks[-1]["status"] == child[-1]["status"] == "ok"
                    direct = subprocess.run([*command, "--session", child_id], timeout=5, **options)
                    assert direct.returncode == 7 and "parent" in direct.stderr and len(requests) == 3, direct
                    follow = [*command, "--session", parent[0]["id"]]
                    follow[follow.index("parent")] = "second"
                    follow[follow.index("Delegate")] = "Continue"
                    result = subprocess.run(follow, timeout=8, **options)
                    assert result.returncode == 0 and len(requests) == 6, result
                    messages = requests[4]["messages"]
                    assert [message["content"] for message in messages[-3:]] == [
                        "Child request", "Response 2", "Follow up",
                    ]
                    assert "Response 5" in requests[5]["messages"][-1]["content"]
                    assert json.loads(result.stdout)["ledger"][0]["session"] == child_id
                    assert len(list(sessions.glob("*.jsonl"))) == 2
                    history = (sessions / f"{child_id}.jsonl").read_bytes().splitlines()
                    turns = [entry for line in history if (entry := json.loads(line))["type"] == "turn"]
                    assert len(turns) == 2 and turns[0]["run_id"] != turns[1]["run_id"]
                elif case == "interrupt":
                    assert process.returncode == -signal.SIGKILL
                    snapshots = {path: path.read_bytes() for path in sessions.glob("*.jsonl")}
                    for session in (parent[0]["id"], child[0]["id"]):
                        retry = subprocess.run([*command, "--session", session], timeout=5, **options)
                        assert retry.returncode == 7, retry
                        if session == parent[0]["id"]:
                            assert json.loads(retry.stdout)["effects"] == "unknown"
                    assert len(requests) == 2
                    assert all(path.read_bytes() == data for path, data in snapshots.items())
                else:
                    expected = "cancelled" if case == "cancel" else "ok"
                    assert process.returncode == (6 if case == "cancel" else 0), (output, errors)
                    assert json.loads(output) == parent[-1]["result"]
                    assert child[-1]["status"] == tasks[-1]["status"] == parent[-1]["status"] == expected
                    if case == "cancel":
                        assert len(requests) == 2
                    else:
                        assert len(requests) == 4
                        assert "no operator is attending" in requests[2]["messages"][-1]["content"]
        finally:
            release.set()
            if process.poll() is None:
                process.kill()
                process.wait()
            server.shutdown()
            thread.join()
    print("PASS local child", case, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    candidate = parser.parse_args().binary.resolve(strict=True)
    for scenario in ("revoke", "approval", "follow", "cancel", "interrupt"):
        with tempfile.TemporaryDirectory() as directory:
            verify(candidate, Path(directory), scenario)
