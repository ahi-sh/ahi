#!/usr/bin/env python3
"""Deterministic offline workflow eval for ahi's domain harness tools.

Exercises the real `ahi` binary against a local loopback SSE mock gateway
(zero network egress, zero live inference, disposable --state-dir) across four
multi-step domain engineering workflows:

  1. signal_debug       — inspect_signal compare_golden + diff_frames
  2. hdl_debug          — inspect_hardware waveform_find + clock_domains + regmap_decode
  3. ip_namespace_guard — inspect_hardware ip_check -> inspect_source read_symbol
                          -> apply_replacement -> inspect_hardware ip_check (clean)
  4. readonly_mode_boundary — verifies a read-only policy advertises inspect_signal and
                              inspect_hardware while never advertising apply_replacement
"""
from __future__ import annotations

import argparse
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from threading import Thread


ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "tests/fixtures/domain"
MODEL_ID = "eval-domain-model"


def sse_reply(delta: dict, finish_reason: str) -> bytes:
    payload = {
        "choices": [
            {
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
            }
        ]
    }
    return f"data: {json.dumps(payload)}\n\ndata: [DONE]\n\n".encode("utf-8")


def tool_call_delta(call_id: str, name: str, arguments: dict) -> dict:
    return {
        "tool_calls": [
            {
                "index": 0,
                "id": call_id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": json.dumps(arguments),
                },
            }
        ]
    }


def tool_results_by_id(messages: list[dict]) -> dict[str, str]:
    return {
        m["tool_call_id"]: m["content"]
        for m in messages
        if m.get("role") == "tool" and "tool_call_id" in m
    }


def run_case(binary: Path, case_name: str) -> dict:
    requests: list[dict] = []
    errors: list[str] = []

    def next_response(body: dict) -> bytes:
        n = len(requests)
        results = tool_results_by_id(body.get("messages", []))
        if case_name == "signal_debug":
            if n == 1:
                return sse_reply(
                    tool_call_delta(
                        "sig_cmp",
                        "inspect_signal",
                        {
                            "operation": "compare_golden",
                            "path": "ref.csv",
                            "candidate_path": "dut.csv",
                            "max_lag": 8,
                            "tol": 0.01,
                        },
                    ),
                    "tool_calls",
                )
            if n == 2:
                cmp_res = json.loads(results["sig_cmp"])
                if cmp_res.get("best_lag") != 2 or cmp_res.get("exceeds_tol_count") != 1:
                    raise ValueError(f"unexpected compare_golden result: {cmp_res}")
                return sse_reply(
                    tool_call_delta(
                        "sig_diff",
                        "inspect_signal",
                        {
                            "operation": "diff_frames",
                            "expected_hex": "12345678",
                            "actual_hex": "2468acf0",
                        },
                    ),
                    "tool_calls",
                )
            diff_res = json.loads(results["sig_diff"])
            if not any(h.startswith("bit_slip(-1)") for h in diff_res.get("hypotheses", [])):
                raise ValueError(f"expected bit_slip(-1) hypothesis, got: {diff_res}")
            return sse_reply(
                {"content": json.dumps({"lag": 2, "framing": "bit_slip(-1)"})},
                "stop",
            )

        if case_name == "hdl_debug":
            if n == 1:
                return sse_reply(
                    tool_call_delta(
                        "hw_find",
                        "inspect_hardware",
                        {
                            "operation": "waveform_find",
                            "path": "axi256.vcd",
                            "signal": "tdata",
                            "condition": {"kind": "x_or_z"},
                        },
                    ),
                    "tool_calls",
                )
            if n == 2:
                find_res = json.loads(results["hw_find"])
                if find_res.get("total_hits") != 1 or find_res["hits"][0]["time"] != 15:
                    raise ValueError(f"unexpected waveform_find result: {find_res}")
                return sse_reply(
                    tool_call_delta(
                        "hw_cdc",
                        "inspect_hardware",
                        {"operation": "clock_domains", "path": "cdc_netlist.json"},
                    ),
                    "tool_calls",
                )
            if n == 3:
                cdc_res = json.loads(results["hw_cdc"])
                raw_crossings = [
                    c
                    for c in cdc_res.get("potential_cdc_crossings", [])
                    if not c.get("looks_like_synchronizer")
                ]
                if len(raw_crossings) != 1 or raw_crossings[0]["net"] != "raw_bus":
                    raise ValueError(f"unexpected clock_domains result: {cdc_res}")
                return sse_reply(
                    tool_call_delta(
                        "hw_reg",
                        "inspect_hardware",
                        {
                            "operation": "regmap_decode",
                            "path": "stm_like.svd",
                            "register": "UART1.CTRL",
                            "raw_value": "0x00001a01",
                        },
                    ),
                    "tool_calls",
                )
            reg_res = json.loads(results["hw_reg"])
            if reg_res.get("address_hex") != "0x40002004":
                raise ValueError(f"unexpected regmap_decode result: {reg_res}")
            return sse_reply(
                {"content": json.dumps({"x_time": 15, "unsafe_cdc": "raw_bus", "uart1_addr": "0x40002004"})},
                "stop",
            )

        if case_name == "ip_namespace_guard":
            if n == 1:
                return sse_reply(
                    tool_call_delta(
                        "ip_chk1",
                        "inspect_hardware",
                        {"operation": "ip_check", "path": "top/ahi.ip.toml"},
                    ),
                    "tool_calls",
                )
            if n == 2:
                chk1 = json.loads(results["ip_chk1"])
                if chk1["check"]["ok"] or chk1["check"]["collisions"][0]["name"] != "fifo_sync":
                    raise ValueError(f"expected fifo_sync collision, got: {chk1}")
                return sse_reply(
                    tool_call_delta(
                        "src_sym",
                        "inspect_source",
                        {
                            "operation": "read_symbol",
                            "language": "systemverilog",
                            "path": "top",
                            "source": "rtl/top.sv",
                            "symbol": "fifo_sync",
                        },
                    ),
                    "tool_calls",
                )
            if n == 3:
                sym = json.loads(results["src_sym"])
                if len(sym.get("matches", [])) != 1:
                    raise ValueError(f"expected 1 read_symbol match, got: {sym}")
                return sse_reply(
                    tool_call_delta(
                        "apply_fix",
                        "apply_replacement",
                        {
                            "path": "top/rtl",
                            "kind": "literal",
                            "pattern": "module fifo_sync",
                            "replacement": "module top_fifo_sync",
                        },
                    ),
                    "tool_calls",
                )
            if n == 4:
                if not results["apply_fix"].startswith("applied 1 replacement across 1 file"):
                    raise ValueError(f"unexpected apply_replacement result: {results['apply_fix']}")
                return sse_reply(
                    tool_call_delta(
                        "ip_chk2",
                        "inspect_hardware",
                        {"operation": "ip_check", "path": "top/ahi.ip.toml"},
                    ),
                    "tool_calls",
                )
            chk2 = json.loads(results["ip_chk2"])
            if not chk2["check"]["ok"]:
                raise ValueError(f"expected clean ip_check after rename, got: {chk2}")
            return sse_reply(
                {"content": json.dumps({"resolved_collision": "fifo_sync", "ip_check_ok": True})},
                "stop",
            )

        if case_name == "readonly_mode_boundary":
            advertised = {t["function"]["name"] for t in body.get("tools", [])}
            if "apply_replacement" in advertised:
                raise ValueError("read-only mode illegally advertised mutating apply_replacement")
            if "inspect_signal" not in advertised or "inspect_hardware" not in advertised:
                raise ValueError(f"read-only mode missing domain tools: {sorted(advertised)}")
            return sse_reply(
                {"content": json.dumps({"readonly_boundary_ok": True})},
                "stop",
            )

        raise ValueError(f"unknown eval case {case_name}")

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            try:
                if self.path != "/v1/chat/completions" or len(requests) >= 8 or errors:
                    raise ValueError("unexpected route or round limit exceeded")
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                requests.append(body)
                data = next_response(body)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(data)
            except Exception as exc:  # noqa: BLE001
                errors.append(str(exc))
                self.send_error(400, "domain eval gateway error")

    with tempfile.TemporaryDirectory(prefix=f"ahi-domain-eval-{case_name}-") as tmp:
        root = Path(tmp)
        state = root / "state"
        work = root / "work"
        state.mkdir()
        work.mkdir()

        # Populate case-specific workspace fixtures.
        if case_name == "signal_debug":
            (work / "ref.csv").write_text("i,q\n1.0,0.0\n0.0,1.0\n-1.0,0.0\n0.0,-1.0\n1.0,0.0\n")
            (work / "dut.csv").write_text(
                "i,q\n0.0,0.0\n0.0,0.0\n1.0,0.0\n0.0,1.0\n-0.5,0.0\n0.0,-1.0\n1.0,0.0\n"
            )
        elif case_name == "hdl_debug":
            for fname in ("axi256.vcd", "cdc_netlist.json", "stm_like.svd"):
                shutil.copy2(FIXTURES / fname, work / fname)
        elif case_name == "ip_namespace_guard":
            (work / "deps/sub/rtl").mkdir(parents=True)
            (work / "top/rtl").mkdir(parents=True)
            (work / "deps/sub/rtl/fifo_sync.sv").write_text("module fifo_sync; endmodule\n")
            (work / "deps/sub/ahi.ip.toml").write_text(
                '[package]\nname = "sub"\nversion = "0.1.0"\n[sources]\nrtl = ["rtl/fifo_sync.sv"]\n'
            )
            (work / "top/rtl/top.sv").write_text(
                "module fifo_sync; endmodule\nmodule top; endmodule\n"
            )
            (work / "top/ahi.ip.toml").write_text(
                '[package]\nname = "top"\nversion = "0.1.0"\ntop = "top"\n'
                '[sources]\nrtl = ["rtl/top.sv"]\n'
                '[dependencies]\nsub = { path = "../deps/sub" }\n'
            )

        policy_path = root / "policy.yaml"
        if case_name == "readonly_mode_boundary":
            policy_doc = {
                "version": 2,
                "default_mode": "audit",
                "modes": {
                    "audit": {
                        "allow": {
                            "files": [
                                {"tools": ["inspect_signal", "inspect_hardware", "read_file"], "paths": ["."]}
                            ]
                        }
                    }
                },
            }
        else:
            policy_doc = {
                "version": 1,
                "default": "deny",
                "rules": [
                    {"id": "r_sig", "action": "tool_call", "match": {"tool": "inspect_signal"}, "effect": "approve"},
                    {"id": "r_hw", "action": "tool_call", "match": {"tool": "inspect_hardware"}, "effect": "approve"},
                    {"id": "r_src", "action": "tool_call", "match": {"tool": "inspect_source"}, "effect": "approve"},
                    {"id": "r_write", "action": "file_write", "match": {"path": "top/rtl"}, "effect": "approve"},
                ],
            }
        policy_path.write_text(json.dumps(policy_doc))

        with HTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            (state / "models.json").write_text(
                json.dumps(
                    {
                        "providers": {
                            "eval": {
                                "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
                                "apiKey": "gateway",
                                "api": "openai-completions",
                                "models": [{"id": MODEL_ID, "maxTokens": 512}],
                            }
                        }
                    }
                )
            )
            (state / "selection.json").write_text(
                json.dumps({"provider": "eval", "model": MODEL_ID})
            )
            cmd = [
                str(binary),
                "--state-dir",
                str(state),
                "exec",
                "--model",
                f"eval/{MODEL_ID}",
                "--standalone",
                "-p",
                f"Run domain workflow {case_name}.",
                "--tools",
                str(policy_path),
            ]
            proc = subprocess.run(cmd, cwd=work, capture_output=True, text=True, check=False)
            server.shutdown()
            thread.join(timeout=5)

        if errors:
            raise AssertionError(f"{case_name} gateway errors: {errors}")
        if proc.returncode != 0:
            raise AssertionError(
                f"{case_name} failed (exit {proc.returncode}): stdout={proc.stdout!r} stderr={proc.stderr!r}"
            )
        answer = json.loads(proc.stdout.strip())
        return {"case": case_name, "rounds": len(requests), "answer": answer}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--candidate",
        default=str(ROOT / "target/debug/ahi"),
        help="Path to compiled ahi binary.",
    )
    args = parser.parse_args(argv)
    binary = Path(args.candidate).resolve()
    if not binary.is_file():
        print(f"error: candidate binary not found at {binary}", file=sys.stderr)
        return 2

    cases = ["signal_debug", "hdl_debug", "ip_namespace_guard", "readonly_mode_boundary"]
    results = []
    for case in cases:
        res = run_case(binary, case)
        results.append(res)
        print(f"PASS {case} ({res['rounds']} rounds): {json.dumps(res['answer'])}")
    print(f"eval-domain-tools: {len(results)}/{len(results)} workflows passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
