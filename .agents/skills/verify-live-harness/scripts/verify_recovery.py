"""Check session recovery with disposable POSIX processes and a local provider."""

import argparse
import json
import signal
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Event, Thread


def verify(binary: Path, root: Path, interrupt_at: int | None) -> None:
    state, work = root / "state", root / "work"
    state.mkdir()
    work.mkdir()
    target = work / "record.txt"
    target.write_text("before\n")
    policy = root / "policy.yaml"
    rule = {
        "id": "edit",
        "action": "file_write",
        "effect": "approve",
        "match": {"path": target.name, "tool": "edit_file"},
    }
    policy.write_text(json.dumps({"version": 1, "default": "deny", "rules": [rule]}))
    requests = []
    paused = Event()
    release = Event()

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            requests.append(json.loads(body))
            if len(requests) == interrupt_at:
                paused.set()
                release.wait(timeout=30)
                return
            if len(requests) == 1:
                arguments = {"path": target.name, "old": "before", "new": "after"}
                call = {
                    "index": 0,
                    "type": "function",
                    "id": "edit-1",
                    "function": {"name": "edit_file", "arguments": json.dumps(arguments)},
                }
                delta = {"content": "Editing. ", "tool_calls": [call]}
                reason = "tool_calls"
            else:
                delta, reason = {"content": "Complete. 界"}, "stop"
            choice = {"index": 0, "delta": delta, "finish_reason": reason}
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            data = json.dumps({"choices": [choice]})
            self.wfile.write(f"data: {data}\n\ndata: [DONE]\n\n".encode())

    environment = {"HOME": str(root), "PATH": "/usr/bin:/bin"}

    def turn(run_id="recovery-1", prompt="Edit the record.", workspace=work):
        return [
            "exec", "--standalone", "--format", "json", "--model", "eval/fixture",
            "--workdir", workspace, "--tools", policy, "--run-id", run_id, "-p", prompt,
        ]

    def run(*args, expected=0, directory=state):
        result = subprocess.run(
            [binary, "--state-dir", directory, *args],
            cwd=work, env=environment, capture_output=True, text=True, timeout=10,
        )
        if result.returncode != expected:
            raise RuntimeError(f"expected exit {expected}, received {result}")
        return result

    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        provider = {
            "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
            "apiKey": "gateway", "api": "openai-completions",
            "models": [{"id": "fixture", "maxTokens": 768}],
        }
        models = json.dumps({"providers": {"eval": provider}})
        (state / "models.json").write_text(models)
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            if interrupt_at is None:
                original = json.loads(run(*turn()).stdout)
                assert original["status"] == "ok" and original["effects"] == "some"
                assert original["text"] == "Editing. Complete. 界", original
                session_id = original["session"]
            else:
                process = subprocess.Popen(
                    [binary, "--state-dir", state, *turn()], cwd=work, env=environment,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                )
                try:
                    if not paused.wait(timeout=10):
                        raise RuntimeError("provider never reached interruption")
                    row = json.loads(run("session", "list", "--json").stdout)
                    session_id = row["id"]
                    assert row["entries"] >= 1 and row["turns"] == 0
                    run("session", "show", session_id)
                    contender = run(*turn(), "--session", session_id, expected=7)
                    assert "held" in contender.stderr, contender
                finally:
                    process.kill()
                    output = process.communicate(timeout=5)
                    release.set()
                assert process.returncode == -signal.SIGKILL, output

            transcript = state / "sessions" / f"{session_id}.jsonl"
            snapshot = transcript.read_bytes()
            expected = 7 if interrupt_at else 0
            resume = ["--session", session_id]
            retry = [*turn(), *resume]
            replay = json.loads(run(*retry, expected=expected).stdout)
            assert replay["run_id"] == "recovery-1" and replay["session"] == session_id
            if interrupt_at:
                assert replay["status"] == "failed" and replay["effects"] == "unknown"
                assert replay["error"]["kind"] == "session"
                refused = run(*turn(run_id="recovery-2"), *resume, expected=7)
                assert "recovery-1" in refused.stderr, refused
            else:
                assert replay == original, (replay, original)
            conflict = run(*turn(prompt="Change the request."), *resume, expected=7)
            assert "different prompt" in conflict.stderr, conflict
            alternate = root / "alternate"
            alternate.mkdir()
            moved = run(*turn(workspace=alternate), *resume, expected=7)
            assert "workdir" in moved.stderr, moved
            changed = run(*retry, "--thinking", "high", expected=7)
            assert "thinking" in changed.stderr, changed
            assert transcript.read_bytes() == snapshot

            exported = root / "export.jsonl"
            run("session", "export", session_id, "--to", exported)
            replica = root / "replica"
            replica.mkdir()
            (replica / "models.json").write_text(models)
            run("session", "import", exported, directory=replica)
            restored = run(*retry, expected=expected, directory=replica)
            assert json.loads(restored.stdout) == replay
            if interrupt_at is None:
                verify_terminal_cuts(run, replica, session_id, retry)
            assert len(requests) == (interrupt_at or 2), len(requests)
            assert target.read_text() == ("before\n" if interrupt_at == 1 else "after\n")
            label = f"killed at request {interrupt_at}" if interrupt_at else "settled"
            print("PASS", label, "requests", len(requests), "effects", replay["effects"])
            if interrupt_at is None:
                verify_legacy(run, root, work, models, turn)
                assert len(requests) == 3
        finally:
            release.set()
            server.shutdown()
            thread.join()


def verify_legacy(run, root, work, models, turn):
    state = root / "legacy"
    sessions = state / "sessions"
    sessions.mkdir(parents=True)
    (state / "models.json").write_text(models)
    identifier = "11111111-2222-4333-8444-555555555555"
    path = sessions / f"{identifier}.jsonl"
    header = {
        "type": "session", "schema": 1, "id": identifier, "cwd": str(work),
        "started": "2026-01-01T00:00:00Z", "gateway": "eval", "model": "fixture",
    }
    unknown = {"seq": 1, "parent": None, "type": "telemetry", "watts": 3}
    original = (json.dumps(header) + "\n" + json.dumps(unknown) + "\n").encode()
    path.write_bytes(original)
    run("session", "show", identifier, directory=state)
    assert path.read_bytes() == original
    arguments = [*turn(prompt="Continue the session."), "--session", identifier]
    outcome = json.loads(run(*arguments, directory=state).stdout)
    assert json.loads(run(*arguments, directory=state).stdout) == outcome
    assert (sessions / "v1" / path.name).read_bytes() == original
    records = [json.loads(line) for line in path.read_bytes().splitlines()]
    assert records[0]["schema"] == 2 and records[1]["watts"] == 3
    print("PASS schema 1 migration, archive and unknown entry")


def verify_terminal_cuts(run, replica: Path, session_id: str, retry: list) -> None:
    transcript = replica / "sessions" / f"{session_id}.jsonl"
    snapshot = transcript.read_bytes()
    lines = snapshot.splitlines(keepends=True)
    assert json.loads(lines[-2])["role"] == "assistant"
    assert json.loads(lines[-1])["type"] == "turn"
    prefix = b"".join(lines[:-2])
    torn = lines[-2][: lines[-2].index("界".encode()) + 1]
    for partial in (torn, lines[-2]):
        transcript.write_bytes(prefix + partial)
        row = json.loads(run("session", "list", "--json", directory=replica).stdout)
        assert row["bytes"] == len(prefix) and row["turns"] == 0
        exported = replica / f"prefix-{len(partial)}.jsonl"
        run("session", "export", session_id, "--to", exported, directory=replica)
        assert exported.read_bytes() == prefix
        assert transcript.read_bytes() == prefix + partial
        result = run(*retry, expected=7, directory=replica)
        assert json.loads(result.stdout)["effects"] == "unknown"
        assert transcript.read_bytes() == prefix

    result_index = next(i for i, line in enumerate(lines) if json.loads(line).get("role") == "tool")
    proposal = b"".join(lines[:result_index])
    transcript.write_bytes(proposal)
    notice = run("session", "show", session_id, directory=replica).stdout
    assert "edit_file" in notice and "has no result" in notice, notice
    assert json.loads(run(*retry, expected=7, directory=replica).stdout)["effects"] == "unknown"
    assert transcript.read_bytes() == proposal

    corrupt = snapshot.replace(b"Edit the record.", b"Read the record.", 1)
    assert corrupt != snapshot
    transcript.write_bytes(corrupt)
    refusal = run("session", "show", session_id, directory=replica, expected=1)
    assert "checksum" in refusal.stderr, refusal
    run(*retry, expected=7, directory=replica)
    assert transcript.read_bytes() == corrupt
    print("PASS terminal cuts, unresolved tool and interior checksum rejection")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    for request_number in (None, 1, 2):
        with tempfile.TemporaryDirectory() as directory:
            verify(binary, Path(directory), request_number)
