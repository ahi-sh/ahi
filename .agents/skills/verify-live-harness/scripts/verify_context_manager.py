"""Measure replay of duplicate searches using a scripted loopback provider."""

import argparse
import json
import subprocess
import tempfile
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread

SEARCH = {"path": "records", "pattern": "^station-", "limit": 200}
PROMPT = "Report the last station identifier in records/data.txt."


def latest_evidence(messages: list) -> str:
    results = {m["tool_call_id"]: m["content"] for m in messages if m["role"] == "tool"}
    last = messages[-1]["content"]
    marker = "[identical search_files output retained at call "
    if last.startswith(marker):
        last = results[last[len(marker):].split("]")[0]]
    return last.split("\n[Repeated retrieval:")[0]


def measure(binary: Path, root: Path, rounds: int) -> dict:
    state, work = root / "state", root / "work"
    state.mkdir()
    (work / "records").mkdir(parents=True)
    (work / "ahi.tools.yaml").write_text(
        "version: 1\ndefault: deny\nrules:\n"
        "- id: station-search\n  action: tool_call\n"
        "  match: {tool: search_files, path: records}\n  effect: approve\n"
    )
    rows = [f"station-{i:03} " + "x" * 190 for i in range(1, 181)]
    (work / "records/data.txt").write_text("\n".join(rows) + "\n")
    expected = "\n".join(f"records/data.txt:{i}:{row}" for i, row in enumerate(rows, 1))
    bodies = []

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args: object) -> None:
            pass

        def do_POST(self) -> None:
            index = len(bodies)
            bodies.append(self.rfile.read(int(self.headers["Content-Length"])))
            if index < rounds:
                delta = {"tool_calls": [{
                    "id": f"search-{index}", "index": 0, "type": "function",
                    "function": {"name": "search_files", "arguments": json.dumps(SEARCH)},
                }]}
                reason = "tool_calls"
            else:
                evidence = latest_evidence(json.loads(bodies[-1])["messages"])
                station = evidence.rsplit("\n", 1)[-1].split(":")[-1].partition(" ")[0]
                delta = {"content": station or "no evidence"}
                reason = "stop"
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
        (state / "models.json").write_text(json.dumps({"providers": {"eval": provider}}))
        worker = Thread(target=server.serve_forever, args=(0.05,))
        worker.start()
        try:
            start = time.monotonic()
            run = subprocess.run(
                [binary, "--state-dir", state, "exec", "--model", "eval/fixture",
                 "--format", "json", "-p", PROMPT],
                cwd=work, env={"HOME": str(root), "PATH": "/usr/bin:/bin"},
                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30,
            )
            elapsed = time.monotonic() - start
        finally:
            server.shutdown()
            worker.join()

    assert run.returncode == 0, run.stderr
    doc = json.loads(run.stdout)
    assert doc["effects"] == "none" and doc["text"] == "station-180", doc
    stats = doc["tools"]
    assert stats["rounds"] == stats["calls"] == rounds, stats
    assert stats["errors"] == stats["denied"] == 0, stats
    assert len(bodies) == rounds + 1
    schemas = json.loads(bodies[0])["tools"]
    previous = []
    changed = []
    for index, body in enumerate(bodies):
        request = json.loads(body)
        assert request["tools"] == schemas
        messages = request["messages"]
        if messages[:len(previous)] != previous:
            changed.append(index + 1)
        previous = messages
        results = [m for m in messages if m["role"] == "tool"]
        assert [r["tool_call_id"] for r in results] == [f"search-{i}" for i in range(index)]
        if results:
            assert latest_evidence(messages) == expected, index

    recording = state / "sessions" / (doc["session"] + ".jsonl")
    entries = map(json.loads, recording.read_text().splitlines())
    originals = [entry["result"] for entry in entries
                 if isinstance(entry.get("result"), dict) and "call_id" in entry["result"]]
    assert len(originals) == rounds, len(originals)
    for i, result in enumerate(originals):
        assert result["call_id"] == f"search-{i}" and result["content"] == expected, i
    schema_bytes = json.dumps(schemas, ensure_ascii=False, separators=(",", ":")).encode()
    return {
        "requests": len(bodies),
        "last_bytes": len(bodies[-1]),
        "total_bytes": sum(map(len, bodies)),
        "tools_array_bytes_per_request": len(schema_bytes),
        "changed_message_prefix_requests": changed,
        "elapsed_ms": round(elapsed * 1000, 1),
        "provider_cache_hit_rate": None,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--baseline", type=Path, help="Unmodified ahi binary for comparison")
    parser.add_argument("--rounds", type=int, choices=(16, 32), default=16)
    args = parser.parse_args()
    results = {}
    for label, binary in (("baseline", args.baseline), ("candidate", args.binary)):
        if binary:
            with tempfile.TemporaryDirectory() as directory:
                results[label] = measure(binary.resolve(strict=True), Path(directory), args.rounds)
                print(label, json.dumps(results[label]), flush=True)
    assert not results["candidate"]["changed_message_prefix_requests"]
    assert results["candidate"]["last_bytes"] < 65536
    if args.baseline:
        for key in ("last_bytes", "total_bytes"):
            ratio = results["baseline"][key] / results["candidate"][key]
            print(f"{key} reduction factor: {ratio:.2f}x")
        assert results["baseline"]["last_bytes"] >= 10 * results["candidate"]["last_bytes"]
        if args.rounds == 32:
            assert results["baseline"]["total_bytes"] >= 10 * results["candidate"]["total_bytes"]


if __name__ == "__main__":
    main()
