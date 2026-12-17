"""Compare release binaries on scripted tool rounds through ahi exec and loopback."""

import argparse
import json
import os
from pathlib import Path
from http.server import BaseHTTPRequestHandler, HTTPServer
from statistics import median
import subprocess
import tempfile
from threading import Thread
from time import perf_counter_ns


def turn(binary, work, case, name, arguments, expected):
    times = []
    answers = []

    class Relay(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if not times:
                delta = {"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                         "function": {"name": name, "arguments": json.dumps(arguments)}}]}
                reason = "tool_calls"
            else:
                times.append(perf_counter_ns())
                answers.append(body["messages"][-1])
                delta, reason = {"content": "done"}, "stop"
            chunk = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if not times:
                times.append(perf_counter_ns())
            self.wfile.write(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())

    with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Relay) as server:
        state = Path(tmp)
        provider = dict(baseUrl=f"http://127.0.0.1:{server.server_port}/v1",
                        api="openai-completions", apiKey="gateway", models=[{"id": "fixture"}])
        (state / "models.json").write_text(json.dumps({"providers": {"local": provider}}))
        action, match = ("command", arguments) if name == "run_command" else ("tool_call", {"tool": name})
        rules = [dict(id="test", action=action, match=match, effect="approve")]
        policy = state / "policy.yaml"
        policy.write_text(json.dumps(dict(version=1, default="deny", rules=rules)))
        thread = Thread(target=server.serve_forever, args=(0.005,))
        thread.start()
        try:
            result = subprocess.run(
                [binary, "--state-dir", state, "exec", "--model", "local/fixture",
                 "--format", "json", "--tools", policy, "--timeout", "15", "-p", case],
                cwd=work, env={"HOME": tmp, "PATH": os.defpath}, stdin=subprocess.DEVNULL,
                capture_output=True, text=True, timeout=20)
        finally:
            server.shutdown()
            thread.join()
        if (result.returncode or len(times) != 2 or answers[0]["role"] != "tool"
                or expected not in answers[0]["content"] or json.loads(result.stdout)["text"] != "done"):
            raise RuntimeError((case, result.stderr, answers))
        return (times[1] - times[0]) / 1e6, answers[0]["content"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    binaries = [args.baseline.resolve(strict=True), args.candidate.resolve(strict=True)]
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        cases = []
        for case, line, count in [("small", "let x = value;\n", 100),
                                  ("source", "    let value = entries.get(index).copied().unwrap_or_default();\n", 131072),
                                  ("records", "id,1234\n", 1048576),
                                  ("records_32MiB", "id,1234\n", 4194304),
                                  ("records_64MiB", "id,1234\n", 8388608)]:
            (work / case).write_text(line * count)
            cases.append((case, "read_file", dict(path=case, offset=count // 2, limit=40),
                          f"[lines {count // 2}-{count // 2 + 39} of {count}]"))
        if os.name == "posix":
            cases.append(("printf", "run_command", {"argv": ["printf", "ready"]}, "exit 0\n--- stdout\nready"))
        for case in cases:
            samples = [[], []]
            reference = None
            for pair in range(22):
                for arm in ((0, 1) if pair % 2 == 0 else (1, 0)):
                    elapsed, content = turn(binaries[arm], work, *case)
                    if reference is not None and content != reference:
                        raise ValueError(f"Tool result changed for {case[0]}")
                    reference = content
                    if pair >= 2:
                        samples[arm].append(elapsed)
            before, after = map(median, samples)
            print(f"{case[0]} median {before:.3f} -> {after:.3f} ms ({before / after:.2f}x)", flush=True)


if __name__ == "__main__":
    main()
