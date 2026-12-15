"""Exercise recorded tool execution against a loopback provider on POSIX."""

import argparse
import json
import resource
import signal
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread


def verify(binary: Path, case: str, root: Path, attempt_limit: int = 0) -> int:
    state, work = root / "state", root / "work"
    state.mkdir()
    work.mkdir()
    original = "value-0\n" + "a" * 3000 + "\n"
    target = work / "record-0.txt"
    target.write_text(original)
    policy = root / "policy.yaml"
    rule = {"id": "edit", "action": "file_write", "effect": "approve",
            "match": {"path": target.name, "tool": "edit_file"}}
    policy.write_text(json.dumps({"version": 1, "default": "deny", "rules": [rule]}))
    requests = []

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            if len(requests) == 1:
                if case == "intent":
                    session, = (state / "sessions").glob("*.jsonl")
                    with session.open("ab") as stream:
                        stream.write(b"\n")
                edits = [("value-0", "changed"), ("changed", "finished")]
                calls = []
                for index, (old, new) in enumerate(edits):
                    arguments = {"path": target.name, "old": old, "new": new}
                    calls.append({
                        "index": index, "id": f"edit-{index}", "type": "function",
                        "function": {"name": "edit_file", "arguments": json.dumps(arguments)},
                    })
                delta, reason = {"tool_calls": calls}, "tool_calls"
            else:
                delta, reason = {"content": "complete"}, "stop"
            choice = {"index": 0, "delta": delta, "finish_reason": reason}
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            body = json.dumps({"choices": [choice]})
            self.wfile.write(f"data: {body}\n\ndata: [DONE]\n\n".encode())

    with HTTPServer(("127.0.0.1", 0), Provider) as server:
        provider = {
            "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
            "apiKey": "gateway", "api": "openai-completions",
            "models": [{"id": "fixture", "maxTokens": 768}],
        }
        (state / "models.json").write_text(json.dumps({"providers": {"eval": provider}}))
        thread = Thread(target=server.serve_forever)
        thread.start()
        limits = resource.getrlimit(resource.RLIMIT_FSIZE)
        try:
            if case == "attempt":
                resource.setrlimit(resource.RLIMIT_FSIZE, (attempt_limit, limits[1]))
            elif case == "result":
                resource.setrlimit(resource.RLIMIT_FSIZE, (4096, limits[1]))
            process = subprocess.run(
                [binary, "--state-dir", state, "exec", "--standalone", "--format", "json",
                 "--model", "eval/fixture", "--tools", policy, "--workdir", work,
                 "-p", "Apply the two edits."],
                cwd=work, env={"HOME": str(root), "PATH": "/usr/bin:/bin"},
                capture_output=True, text=True, timeout=15, restore_signals=False,
            )
        finally:
            resource.setrlimit(resource.RLIMIT_FSIZE, limits)
            server.shutdown()
            thread.join()

    if not process.stdout:
        raise RuntimeError(f"{case} exited {process.returncode}: {process.stderr}")
    result = json.loads(process.stdout)
    transcript = state / "sessions" / (result["session"] + ".jsonl")
    lines = transcript.read_bytes().split(b"\n")
    records = [json.loads(line) for line in lines[:-1] if line]
    first_line = target.read_text().splitlines()[0]
    print(case, "exit", process.returncode, "requests", len(requests),
          "file", first_line, "effects", result["effects"], "records", len(records))
    expected = {"control": "finished", "attempt": "value-0", "intent": "value-0", "result": "changed"}[case]
    assert target.read_text() == original.replace("value-0", expected)
    if case == "control":
        assert process.returncode == 0 and result["status"] == "ok"
        assert len(requests) == 2 and records[-1]["type"] == "turn"
        assert [row["result"]["call_id"] for row in records if "result" in row
                and row.get("role") == "tool"] == ["edit-0", "edit-1"]
        assert records[2]["type"] == "provider_attempt"
        return len(lines[0]) + len(lines[1]) + 2 + len(lines[2]) // 2
    else:
        assert len(requests) == (0 if case == "attempt" else 1) and process.returncode == 7
        assert result["status"] == "failed" and result["error"]["kind"] == "session"
        assert result["recording_error"] and all(row["type"] != "turn" for row in records)
        if case == "attempt":
            assert len(records) == 2 and records[1]["role"] == "operator"
            assert lines[-1] and transcript.stat().st_size == attempt_limit
            assert result["effects"] == "none"
        elif case == "intent":
            assert result["effects"] == "none"
        else:
            assert result["effects"] == "unknown" and transcript.stat().st_size == 4096
    return attempt_limit


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    arguments = parser.parse_args()
    signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
    limit = 0
    for scenario in ("control", "attempt", "intent", "result"):
        with tempfile.TemporaryDirectory() as directory:
            limit = verify(arguments.binary.resolve(strict=True), scenario, Path(directory), limit)
