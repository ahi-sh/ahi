"""Run the bundled SystemVerilog search example against a released ahi binary."""

import argparse
import json
import re
import subprocess
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread


def verify(binary: Path, root: Path, expected_version: str | None) -> None:
    def output(*arguments: str) -> str:
        return subprocess.check_output([binary, *arguments], encoding="utf-8")

    version = output("--version").strip()
    if expected_version is not None and version != f"ahi {expected_version}":
        raise ValueError(f"Expected ahi {expected_version}, received {version}")
    guide = output("tools", "setup")
    (query,) = [
        example
        for block in re.findall(r"```json\s+(.*?)\s+```", guide, re.DOTALL)
        if (example := json.loads(block)).get("language") == "systemverilog"
    ]
    requests = []

    class Gateway(BaseHTTPRequestHandler):
        def do_POST(self):
            requests.append(
                json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            )
            if len(requests) == 1:
                call = {"name": "search_code", "arguments": json.dumps(query)}
                delta = {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "assignment",
                            "type": "function",
                            "function": call,
                        }
                    ]
                }
                reason = "tool_calls"
            else:
                delta = {"content": "Complete"}
                reason = "stop"
            choice = {
                "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]
            }
            body = f"data: {json.dumps(choice)}\n\ndata: [DONE]\n\n".encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    workspace = root / "workspace"
    workspace.mkdir()
    (workspace / "control.sv").write_bytes(
        (
            "interface wiring(input wire d); wire q; assign q = d; endinterface\n"
            "module control(input wire d, output wire q);\n"
            "  /* 🌱é */ assign q = d;\n"
            "  // assign q = d;\n"
            "endmodule\n"
        ).encode("utf-8")
    )
    state = root / "state"
    state.mkdir()
    policy = root / "policy.yaml"
    policy.write_text(
        "version: 1\ndefault: deny\nrules:\n"
        "  - id: search-code\n    action: tool_call\n"
        "    match: {tool: search_code}\n    effect: approve\n",
        encoding="utf-8",
    )
    with HTTPServer(("127.0.0.1", 0), Gateway) as server:
        provider = {
            "api": "openai-completions",
            "apiKey": "gateway",
            "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
            "models": [{"id": "model"}],
        }
        (state / "models.json").write_text(
            json.dumps({"providers": {"local": provider}}), encoding="utf-8"
        )
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            subprocess.run(
                [
                    binary,
                    "--state-dir",
                    state,
                    "--cache-dir",
                    root / "cache",
                    "exec",
                    "--standalone",
                    "--model",
                    "local/model",
                    "--tools",
                    policy,
                    "--timeout",
                    "90",
                    "-p",
                    "Find continuous module assignments.",
                ],
                cwd=workspace,
                stdin=subprocess.DEVNULL,
                check=True,
                timeout=100,
            )
        finally:
            server.shutdown()
            thread.join()

    if len(requests) != 2 or not any(
        tool["function"]["name"] == "search_code" for tool in requests[0]["tools"]
    ):
        raise RuntimeError("Expected a search_code schema and one tool continuation")
    (content,) = [
        message["content"]
        for message in requests[1]["messages"]
        if message.get("role") == "tool" and message.get("tool_call_id") == "assignment"
    ]
    print(f"{version} search_code {json.dumps(query)} -> {content}", flush=True)
    expected = {
        "path": "control.sv",
        "source": "assign q = d;",
        "start": [3, 13],
        "end": [3, 26],
    }
    if json.loads(content) != expected:
        raise ValueError(f"Expected exactly one result at {expected!r}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--expected-version")
    arguments = parser.parse_args()
    with TemporaryDirectory(prefix="ahi-grammar-") as directory:
        verify(
            arguments.binary.resolve(strict=True),
            Path(directory),
            arguments.expected_version,
        )
