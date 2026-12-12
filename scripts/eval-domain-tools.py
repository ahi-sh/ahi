#!/usr/bin/env python3
"""Deterministic offline workflow eval for ahi's domain harness tools.

Exercises the real `ahi` binary against a local loopback SSE mock gateway
(zero network egress, zero live inference, disposable --state-dir) across four
multi-step domain engineering workflows:

  1. signal_debug       — inspect_signal compare_golden + diff_frames
  2. hdl_debug          — inspect_hardware waveform_find + clock_domains + regmap_decode
  3. ip_namespace_guard — inspect_hardware ip_check -> inspect_source read_symbol
                          -> apply_replacement -> inspect_hardware ip_check (clean)
  4. readonly_mode_boundary — verifies a read-only policy advertises read tools
                              while never advertising mutating tools
  5. repo_doc_discovery     — inspect_repo -> inspect_source(markdown, read_symbol)
                              -> read_files -> read_pdf -> git_inspect(file_history)
  6. fast_inner_loop        — edit_files (atomic 2-file edit + auto-checkpoint)
                              -> git_inspect(impact) -> run_command(structured_output)
                              -> workspace_checkpoint(diff + restore)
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
            for forbidden in ("apply_replacement", "edit_files", "workspace_checkpoint"):
                if forbidden in advertised:
                    raise ValueError(
                        f"read-only mode illegally advertised mutating `{forbidden}`"
                    )
            for required in (
                "inspect_signal",
                "inspect_hardware",
                "inspect_repo",
                "read_files",
                "read_pdf",
            ):
                if required not in advertised:
                    raise ValueError(
                        f"read-only mode missing {required}: {sorted(advertised)}"
                    )
            return sse_reply(
                {"content": json.dumps({"readonly_boundary_ok": True})},
                "stop",
            )

        if case_name == "repo_doc_discovery":
            if n == 1:
                return sse_reply(
                    tool_call_delta(
                        "disc_repo",
                        "inspect_repo",
                        {
                            "depth": 3,
                            "include_docs": True,
                            "include_git": True,
                            "include_symbols": True,
                        },
                    ),
                    "tool_calls",
                )
            if n == 2:
                snap = json.loads(results["disc_repo"])
                if not any(m["path"] == "Cargo.toml" for m in snap.get("manifests", [])):
                    raise ValueError(f"inspect_repo missing Cargo.toml manifest: {snap}")
                if not any(d["path"] == "docs/SPEC.md" for d in snap.get("docs", [])):
                    raise ValueError(f"inspect_repo missing docs/SPEC.md index: {snap}")
                if snap.get("git", {}).get("dirty_entries") != 1:
                    raise ValueError(f"expected 1 dirty entry in git summary: {snap}")
                return sse_reply(
                    tool_call_delta(
                        "disc_md",
                        "inspect_source",
                        {
                            "operation": "read_symbol",
                            "language": "markdown",
                            "source": "docs/SPEC.md",
                            "symbol": "policy-engine",
                        },
                    ),
                    "tool_calls",
                )
            if n == 3:
                md = json.loads(results["disc_md"])
                matches = md.get("matches", [])
                if len(matches) != 1 or "Deny always dominates." not in matches[0]["content"]:
                    raise ValueError(f"unexpected markdown read_symbol result: {md}")
                return sse_reply(
                    tool_call_delta(
                        "disc_batch",
                        "read_files",
                        {
                            "files": [
                                {"path": "Cargo.toml"},
                                {"path": "src/lib.rs", "offset": 1, "limit": 5},
                            ]
                        },
                    ),
                    "tool_calls",
                )
            if n == 4:
                batch = results["disc_batch"]
                if "=== Cargo.toml" not in batch or "=== src/lib.rs" not in batch:
                    raise ValueError(f"unexpected read_files batch output: {batch}")
                # Verify multi-path policy enforcement: one denied path blocks the whole batch.
                return sse_reply(
                    tool_call_delta(
                        "disc_denied",
                        "read_files",
                        {
                            "files": [
                                {"path": "Cargo.toml"},
                                {"path": "secrets/key.txt"},
                            ]
                        },
                    ),
                    "tool_calls",
                )
            if n == 5:
                denied_msg = results["disc_denied"]
                if not denied_msg.startswith("denied:") or "SUPER_SECRET_TOKEN" in denied_msg:
                    raise ValueError(f"expected multi-path deny, got: {denied_msg!r}")
                return sse_reply(
                    tool_call_delta(
                        "disc_pdf",
                        "read_pdf",
                        {
                            "path": "docs/datasheet.pdf",
                            "operation": "search",
                            "query": "SPI_CTRL",
                        },
                    ),
                    "tool_calls",
                )
            if n == 6:
                pdf_hits = json.loads(results["disc_pdf"])
                if pdf_hits.get("match_count") != 1 or pdf_hits["matches"][0]["page"] != 1:
                    raise ValueError(f"unexpected read_pdf search result: {pdf_hits}")
                return sse_reply(
                    tool_call_delta(
                        "disc_git",
                        "git_inspect",
                        {
                            "operation": "file_history",
                            "paths": ["README.md", "src/lib.rs"],
                        },
                    ),
                    "tool_calls",
                )
            hist = json.loads(results["disc_git"])
            files = {f["path"]: f for f in hist.get("files", [])}
            if "WT_MODIFIED" not in files["README.md"]["status"] or files["src/lib.rs"]["recent_commit_count"] != 1:
                raise ValueError(f"unexpected file_history result: {hist}")
            return sse_reply(
                {
                    "content": json.dumps(
                        {
                            "manifest": "Cargo.toml",
                            "spec_section": "Policy Engine",
                            "dirty_doc": "README.md",
                            "multi_path_deny_ok": True,
                            "pdf_search_page": 1,
                        }
                    )
                },
                "stop",
            )

        if case_name == "fast_inner_loop":
            if n == 1:
                return sse_reply(
                    tool_call_delta(
                        "il_edit",
                        "edit_files",
                        {
                            "label": "try refactor",
                            "edits": [
                                {"path": "crates/core/src/lib.rs", "old": "1", "new": "\"broken\""},
                                {"path": "crates/core/src/helper.rs", "content": "pub fn h() {}\n"},
                            ],
                        },
                    ),
                    "tool_calls",
                )
            if n == 2:
                if "undo checkpoint: cp-1" not in results["il_edit"]:
                    raise ValueError(f"expected auto-checkpoint cp-1, got: {results['il_edit']}")
                return sse_reply(
                    tool_call_delta("il_impact", "git_inspect", {"operation": "impact"}),
                    "tool_calls",
                )
            if n == 3:
                imp = json.loads(results["il_impact"])
                if imp.get("direct_packages") != ["core"] or imp.get("transitive_dependents") != ["app"]:
                    raise ValueError(f"unexpected impact result: {imp}")
                return sse_reply(
                    tool_call_delta(
                        "il_check",
                        "run_command",
                        {
                            "argv": [
                                sys.executable,
                                "-c",
                                "import sys; sys.stderr.write('error[E0308]: mismatched types\\n --> crates/core/src/lib.rs:1:19\\n'); sys.exit(101)",
                            ],
                            "structured_output": True,
                        },
                    ),
                    "tool_calls",
                )
            if n == 4:
                diag = json.loads(results["il_check"])
                if diag.get("parser") != "rustc" or not diag.get("diagnostics"):
                    raise ValueError(f"unexpected structured_output result: {diag}")
                ctx = diag["diagnostics"][0].get("context", [])
                if not any("\"broken\"" in line for line in ctx):
                    raise ValueError(f"expected auto-inlined source context, got: {diag}")
                return sse_reply(
                    tool_call_delta(
                        "il_restore",
                        "workspace_checkpoint",
                        {"operation": "restore", "id": "cp-1"},
                    ),
                    "tool_calls",
                )
            if "1 file(s) restored, 1 created file(s) removed" not in results["il_restore"]:
                raise ValueError(f"unexpected checkpoint restore output: {results['il_restore']}")
            return sse_reply(
                {
                    "content": json.dumps(
                        {
                            "impact_direct": ["core"],
                            "impact_dependents": ["app"],
                            "structured_diag_code": "E0308",
                            "rolled_back_checkpoint": "cp-1",
                        }
                    )
                },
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
        elif case_name == "repo_doc_discovery":
            (work / "docs").mkdir()
            (work / "src").mkdir()
            (work / "secrets").mkdir()
            (work / "Cargo.toml").write_text('[package]\nname = "eval-demo"\nversion = "0.1.0"\n')
            (work / "README.md").write_text("# Eval Demo\n\n## Quickstart\n\nInitial.\n")
            (work / "docs/SPEC.md").write_text(
                "# Spec\n\n```sh\n# not a heading\n```\n\n## Policy Engine\n\nDeny always dominates.\n"
            )
            (work / "src/lib.rs").write_text("pub fn answer() -> u32 {\n    42\n}\n")
            (work / "secrets/key.txt").write_text("SUPER_SECRET_TOKEN\n")
            # Build a minimal valid PDF datasheet for read_pdf end-to-end verification.
            stream = b"BT /F1 12 Tf 72 720 Td (Register SPI_CTRL offset 0x10) Tj ET"
            pdf_parts = [b"%PDF-1.4\n"]
            offs = []
            for obj_bytes in [
                b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
                b"2 0 obj\n<< /Type /Pages /Count 1 /Kids [3 0 R] /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>\nendobj\n",
                b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>\nendobj\n",
                f"4 0 obj\n<< /Length {len(stream)} >>\nstream\n".encode() + stream + b"\nendstream\nendobj\n",
            ]:
                offs.append(sum(len(p) for p in pdf_parts))
                pdf_parts.append(obj_bytes)
            xref_off = sum(len(p) for p in pdf_parts)
            xref_lines = ["xref", "0 5", "0000000000 65535 f "] + [f"{o:010d} 00000 n " for o in offs]
            pdf_parts.append(
                ("\n".join(xref_lines) + f"\ntrailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").encode()
            )
            (work / "docs/datasheet.pdf").write_bytes(b"".join(pdf_parts))
            git_env = {
                "GIT_CONFIG_GLOBAL": "/dev/null",
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_AUTHOR_NAME": "Eval",
                "GIT_AUTHOR_EMAIL": "eval@example.com",
                "GIT_COMMITTER_NAME": "Eval",
                "GIT_COMMITTER_EMAIL": "eval@example.com",
            }
            subprocess.run(["git", "init", "-q"], cwd=work, env=git_env, check=True)
            subprocess.run(["git", "add", "."], cwd=work, env=git_env, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "initial fixture"], cwd=work, env=git_env, check=True)
            (work / "README.md").write_text("# Eval Demo\n\n## Quickstart\n\nDirty.\n")
        elif case_name == "fast_inner_loop":
            (work / "crates/core/src").mkdir(parents=True)
            (work / "src").mkdir()
            (work / "Cargo.toml").write_text(
                '[workspace]\nmembers = [".", "crates/core"]\n\n'
                '[package]\nname = "app"\nversion = "0.1.0"\n\n'
                '[dependencies]\ncore = { path = "crates/core" }\n'
            )
            (work / "crates/core/Cargo.toml").write_text(
                '[package]\nname = "core"\nversion = "0.1.0"\n'
            )
            (work / "crates/core/src/lib.rs").write_text("pub fn v() -> i32 { 1 }\n")
            (work / "src/lib.rs").write_text("pub fn run() -> i32 { core::v() }\n")
            git_env = {
                "GIT_CONFIG_GLOBAL": "/dev/null",
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_AUTHOR_NAME": "Eval",
                "GIT_AUTHOR_EMAIL": "eval@example.com",
                "GIT_COMMITTER_NAME": "Eval",
                "GIT_COMMITTER_EMAIL": "eval@example.com",
            }
            subprocess.run(["git", "init", "-q"], cwd=work, env=git_env, check=True)
            subprocess.run(["git", "add", "."], cwd=work, env=git_env, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init workspace"], cwd=work, env=git_env, check=True)

        policy_path = root / "policy.yaml"
        if case_name == "readonly_mode_boundary":
            policy_doc = {
                "version": 2,
                "default_mode": "audit",
                "modes": {
                    "audit": {
                        "allow": {
                            "files": [
                                {
                                    "tools": [
                                        "inspect_signal",
                                        "inspect_hardware",
                                        "inspect_repo",
                                        "read_files",
                                        "read_pdf",
                                        "read_file",
                                    ],
                                    "paths": ["."],
                                }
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
                    {"id": "r_repo", "action": "tool_call", "match": {"tool": "inspect_repo"}, "effect": "approve"},
                    {"id": "r_rf", "action": "tool_call", "match": {"tool": "read_files"}, "effect": "approve"},
                    {"id": "r_pdf", "action": "tool_call", "match": {"tool": "read_pdf"}, "effect": "approve"},
                    {"id": "r_deny_secrets", "action": "tool_call", "match": {"tool": "read_files", "path": "secrets"}, "effect": "deny"},
                    {"id": "r_git", "action": "tool_call", "match": {"tool": "git_inspect"}, "effect": "approve"},
                    {"id": "r_write", "action": "file_write", "match": {"path": "top/rtl"}, "effect": "approve"},
                    {"id": "r_write_core", "action": "file_write", "match": {"path": "crates/core"}, "effect": "approve"},
                    {"id": "r_cp_root", "action": "file_write", "match": {"tool": "workspace_checkpoint"}, "effect": "approve"},
                    {"id": "r_py", "action": "command", "match": {"argv": [sys.executable]}, "effect": "approve"},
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

    cases = [
        "signal_debug",
        "hdl_debug",
        "ip_namespace_guard",
        "readonly_mode_boundary",
        "repo_doc_discovery",
        "fast_inner_loop",
    ]
    results = []
    for case in cases:
        res = run_case(binary, case)
        results.append(res)
        print(f"PASS {case} ({res['rounds']} rounds): {json.dumps(res['answer'])}")
    print(f"eval-domain-tools: {len(results)}/{len(results)} workflows passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
