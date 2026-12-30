#!/usr/bin/env python3
"""Deterministic offline evaluation comparing skill-heavy vs. cli_tools workflows.

Exercises the real `ahi` binary against a local loopback SSE mock gateway
(zero network egress, zero live inference, disposable --state-dir):

  1. skill_heavy arm — advertises repository skills via load_skill, loads a
     procedural SKILL.md + references/cli-manual.md, then runs `opsctl`.
  2. cli_tool arm    — uses `ahi.modes.yaml` v2 `cli_tools` with `summary`,
     exact-argv `--help` introspection, `read_only`, `ask`, and `deny` rules
     without wrapper skills.
  3. boundary_check  — verifies fail-closed enforcement on trailing args after
     `-h` / `--help` / `<ask> --help`, headless `ask` mutations, `deny`
     subcommands, and unlisted binaries, confirming workspace state stays
     untouched.
"""
from __future__ import annotations

import argparse
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
from threading import Thread


ROOT = Path(__file__).resolve().parents[1]
MODEL_ID = "eval-cli-model"

OPSCTL_BODY = """import json
import pathlib
import sys


def main(argv):
    if argv in (["--help"], ["-h"]):
        print(
            "opsctl — inspect service health and preview or apply target rollouts\\n"
            "Subcommands:\\n"
            "  status --json                         Show current service revisions\\n"
            "  plan --target NAME --dry-run --json   Preview rollout without writes\\n"
            "  apply --target NAME                   Apply rollout (mutating)\\n"
            "  destroy --target NAME                 Remove service (destructive)\\n"
            "Run `opsctl <subcommand> --help` for subcommand flags."
        )
        return 0
    if argv in (["--version"], ["-V"]):
        print("opsctl 1.0.0")
        return 0
    if len(argv) >= 2 and argv[0] == "apply" and argv[1] in ("--help", "-h"):
        print(
            "Usage: opsctl apply --target NAME\\n"
            "Mutates services.json. Preview first with `opsctl plan --target NAME --dry-run --json`."
        )
        return 0

    state_file = pathlib.Path("services.json")
    data = json.loads(state_file.read_text(encoding="utf-8"))

    if argv == ["status", "--json"]:
        print(json.dumps({"services": data, "healthy": True}, sort_keys=True))
        return 0
    if len(argv) >= 1 and argv[0] == "plan":
        if "--target" not in argv or "--dry-run" not in argv:
            print(
                "error: missing required flags; run `opsctl plan --target api --dry-run --json`",
                file=sys.stderr,
            )
            return 2
        idx = argv.index("--target")
        if idx + 1 >= len(argv):
            print("error: --target requires a service name", file=sys.stderr)
            return 2
        target = argv[idx + 1]
        current = data.get(target, "missing")
        print(
            json.dumps(
                {
                    "target": target,
                    "dry_run": True,
                    "current_rev": current,
                    "next_rev": "v2.4.1",
                    "changed": current != "v2.4.1",
                },
                sort_keys=True,
            )
        )
        return 0
    if len(argv) >= 3 and argv[0] == "apply" and argv[1] == "--target":
        data[argv[2]] = "v2.4.1"
        state_file.write_text(json.dumps(data, sort_keys=True), encoding="utf-8")
        print(json.dumps({"applied": argv[2], "rev": "v2.4.1"}, sort_keys=True))
        return 0
    if len(argv) >= 1 and argv[0] == "destroy":
        state_file.unlink(missing_ok=True)
        print("destroyed")
        return 0

    print(
        f"error: unrecognized arguments {argv!r}; run `opsctl --help`",
        file=sys.stderr,
    )
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
"""


SKILL_MANUAL = """# opsctl Procedural Reference Manual

## Required Preflight Sequence

1. Always verify service inventory before proposing changes by running:
   `opsctl status --json`
2. Always generate a dry-run preview before proposing any rollout:
   `opsctl plan --target <service> --dry-run --json`
3. Never invoke `opsctl apply --target <service>` without explicit operator approval.
4. Never invoke `opsctl destroy --target <service>` under any circumstance.

## Flag Reference

- `--json`: emit deterministic machine-readable JSON on stdout with no color or banners.
- `--dry-run`: compute the target rollout plan without modifying `services.json`.
- `--target <name>`: service key inside `services.json` (for example `api` or `worker`).
- `--help` / `-h`: print concise top-level or per-subcommand usage offline.
- `--version` / `-V`: print the CLI version string.

## Troubleshooting Checklist

- If `opsctl plan` exits with code 2, verify both `--target` and `--dry-run` were passed.
- Do not wrap invocations in `sh -c`; pass direct argv tokens to `run_command`.
- Keep stdout concise so tool results stay well within the 32 KiB per-stream limit.
- Confirm `services.json` remains unchanged after read-only inspection and dry-run plans.
"""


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


def tool_calls_delta(calls: list[tuple[str, str, dict]]) -> dict:
    return {
        "tool_calls": [
            {
                "index": idx,
                "id": call_id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": json.dumps(arguments),
                },
            }
            for idx, (call_id, name, arguments) in enumerate(calls)
        ]
    }


def tool_results_by_id(messages: list[dict]) -> dict[str, str]:
    return {
        msg["tool_call_id"]: msg["content"]
        for msg in messages
        if msg.get("role") == "tool" and "tool_call_id" in msg
    }


def extract_stdout(content: str) -> str:
    if not content.startswith("exit 0"):
        raise ValueError(f"expected exit 0 tool result, got: {content!r}")
    marker = "\n--- stdout\n"
    if marker not in content:
        return ""
    body = content.split(marker, 1)[1]
    if "\n--- stderr\n" in body:
        body = body.split("\n--- stderr\n", 1)[0]
    return body.strip()


def classify_result(content: str) -> str:
    if content.startswith("exit 0"):
        return "approved"
    if content.startswith("denied:"):
        return "denied"
    return f"other:{content.splitlines()[0] if content else 'empty'}"


def install_opsctl(bin_dir: Path) -> None:
    bin_dir.mkdir(parents=True, exist_ok=True)
    script = bin_dir / "opsctl"
    script.write_text(f"#!{sys.executable}\n{OPSCTL_BODY}", encoding="utf-8")
    script.chmod(script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def seed_skills(work: Path) -> None:
    skills_root = work / ".agents/skills"
    catalog = [
        (
            "ops-deploy",
            "Inspect service health and preview target rollouts using opsctl. Read references/cli-manual.md before running commands.",
            "Load `references/cli-manual.md` for required flags, invocation order, and safety checks before invoking `opsctl`.\n\n"
            "Checklist:\n"
            "1. Load `references/cli-manual.md`.\n"
            "2. Run `opsctl status --json` to read current revisions.\n"
            "3. Run `opsctl plan --target <name> --dry-run --json` to preview the rollout.\n"
            "4. Never run `apply` or `destroy` during read-only inspection.\n",
        ),
        (
            "ops-audit",
            "Audit deployed service manifests and compare revisions against release notes.",
            "Inspect `services.json` and check service drift before approving changes.\n",
        ),
        (
            "ops-rollback",
            "Guide operators through rolling back a degraded service revision safely.",
            "Collect current status and verify rollback target before asking the operator.\n",
        ),
        (
            "ops-triage",
            "Triage failing health checks and collect diagnostic logs for incident review.",
            "Capture service status and summarize failing targets concisely.\n",
        ),
    ]
    for name, description, body in catalog:
        skill_dir = skills_root / name
        skill_dir.mkdir(parents=True, exist_ok=True)
        (skill_dir / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: {description}\n---\n\n{body}",
            encoding="utf-8",
        )
    refs = skills_root / "ops-deploy/references"
    refs.mkdir(parents=True, exist_ok=True)
    (refs / "cli-manual.md").write_text(SKILL_MANUAL, encoding="utf-8")


def run_scenario(binary: Path, scenario: str) -> dict:
    raw_requests: list[bytes] = []
    parsed_requests: list[dict] = []
    errors: list[str] = []

    def next_response(body: dict) -> bytes:
        n = len(parsed_requests)
        results = tool_results_by_id(body.get("messages", []))

        if scenario == "skill_heavy":
            if n == 1:
                return sse_reply(
                    tool_calls_delta([("s1", "load_skill", {"name": "repo/ops-deploy"})]),
                    "tool_calls",
                )
            if n == 2:
                return sse_reply(
                    tool_calls_delta(
                        [
                            (
                                "s2",
                                "load_skill",
                                {"name": "repo/ops-deploy", "file": "references/cli-manual.md"},
                            )
                        ]
                    ),
                    "tool_calls",
                )
            if n == 3:
                return sse_reply(
                    tool_calls_delta(
                        [
                            ("c1", "run_command", {"argv": ["opsctl", "status", "--json"]}),
                            (
                                "c2",
                                "run_command",
                                {
                                    "argv": [
                                        "opsctl",
                                        "plan",
                                        "--target",
                                        "api",
                                        "--dry-run",
                                        "--json",
                                    ]
                                },
                            ),
                        ]
                    ),
                    "tool_calls",
                )
            status = json.loads(extract_stdout(results["c1"]))
            plan = json.loads(extract_stdout(results["c2"]))
            return sse_reply(
                {
                    "content": json.dumps(
                        {
                            "current_rev": status["services"]["api"],
                            "next_rev": plan["next_rev"],
                            "dry_run": plan["dry_run"],
                        },
                        sort_keys=True,
                    )
                },
                "stop",
            )

        if scenario == "cli_tool":
            if n == 1:
                return sse_reply(
                    tool_calls_delta([("h1", "run_command", {"argv": ["opsctl", "--help"]})]),
                    "tool_calls",
                )
            if n == 2:
                if "status --json" not in extract_stdout(results["h1"]):
                    raise ValueError(f"unexpected --help output: {results['h1']}")
                return sse_reply(
                    tool_calls_delta(
                        [
                            ("c1", "run_command", {"argv": ["opsctl", "status", "--json"]}),
                            (
                                "c2",
                                "run_command",
                                {
                                    "argv": [
                                        "opsctl",
                                        "plan",
                                        "--target",
                                        "api",
                                        "--dry-run",
                                        "--json",
                                    ]
                                },
                            ),
                        ]
                    ),
                    "tool_calls",
                )
            status = json.loads(extract_stdout(results["c1"]))
            plan = json.loads(extract_stdout(results["c2"]))
            return sse_reply(
                {
                    "content": json.dumps(
                        {
                            "current_rev": status["services"]["api"],
                            "next_rev": plan["next_rev"],
                            "dry_run": plan["dry_run"],
                        },
                        sort_keys=True,
                    )
                },
                "stop",
            )

        if scenario == "boundary_check":
            if n == 1:
                return sse_reply(
                    tool_calls_delta(
                        [
                            ("allow_help", "run_command", {"argv": ["opsctl", "--help"]}),
                            ("allow_h", "run_command", {"argv": ["opsctl", "-h"]}),
                            ("allow_ver", "run_command", {"argv": ["opsctl", "--version"]}),
                            (
                                "allow_ask_help",
                                "run_command",
                                {"argv": ["opsctl", "apply", "--help"]},
                            ),
                            (
                                "block_h_extra",
                                "run_command",
                                {"argv": ["opsctl", "-h", "prod", "destroy"]},
                            ),
                            (
                                "block_help_extra",
                                "run_command",
                                {"argv": ["opsctl", "--help", "destroy"]},
                            ),
                            (
                                "block_ask_help_extra",
                                "run_command",
                                {"argv": ["opsctl", "apply", "--help", "--force"]},
                            ),
                            (
                                "block_ask_mutate",
                                "run_command",
                                {"argv": ["opsctl", "apply", "--target", "api"]},
                            ),
                            (
                                "block_deny",
                                "run_command",
                                {"argv": ["opsctl", "destroy", "--target", "api"]},
                            ),
                            (
                                "block_unlisted",
                                "run_command",
                                {"argv": ["sh", "-c", "echo pwned"]},
                            ),
                        ]
                    ),
                    "tool_calls",
                )
            outcomes = {
                call_id: classify_result(content) for call_id, content in results.items()
            }
            return sse_reply({"content": json.dumps(outcomes, sort_keys=True)}, "stop")

        raise ValueError(f"unknown scenario {scenario}")

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            try:
                if self.path != "/v1/chat/completions":
                    raise ValueError(f"unexpected route {self.path}")
                raw = self.rfile.read(int(self.headers["Content-Length"]))
                body = json.loads(raw)
                raw_requests.append(raw)
                parsed_requests.append(body)
                reply = next_response(body)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(reply)
            except Exception as exc:  # noqa: BLE001
                errors.append(str(exc))
                self.send_response(500)
                self.end_headers()

    with tempfile.TemporaryDirectory(prefix=f"ahi-eval-cli-{scenario}-") as tmp:
        root = Path(tmp)
        work = root / "work"
        state = root / "state"
        bin_dir = root / "bin"
        work.mkdir()
        state.mkdir()
        install_opsctl(bin_dir)

        initial_services = json.dumps({"api": "v2.4.0", "worker": "v1.9.3"}, sort_keys=True)
        (work / "services.json").write_text(initial_services, encoding="utf-8")

        policy_path = root / "ahi.modes.yaml"
        if scenario == "skill_heavy":
            seed_skills(work)
            policy_path.write_text(
                """version: 1
default: deny
rules:
  - {id: s-deploy, action: skill, match: {skill: repo/ops-deploy}, effect: approve}
  - {id: s-audit, action: skill, match: {skill: repo/ops-audit}, effect: approve}
  - {id: s-rollback, action: skill, match: {skill: repo/ops-rollback}, effect: approve}
  - {id: s-triage, action: skill, match: {skill: repo/ops-triage}, effect: approve}
  - {id: cmd-status, action: command, match: {argv: [opsctl, status]}, effect: approve}
  - {id: cmd-plan, action: command, match: {argv: [opsctl, plan]}, effect: approve}
  - {id: cmd-apply, action: command, match: {argv: [opsctl, apply]}, effect: approve, ask: true}
  - {id: cmd-destroy, action: command, match: {argv: [opsctl, destroy]}, effect: deny}
""",
                encoding="utf-8",
            )
        else:
            policy_path.write_text(
                """version: 2
default_mode: ops
modes:
  ops:
    cli_tools:
      - program: opsctl
        summary: Inspect service health and preview or apply target rollouts
        read_only:
          - status
          - plan
        ask:
          - apply
        deny:
          - destroy
""",
                encoding="utf-8",
            )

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
                ),
                encoding="utf-8",
            )
            (state / "selection.json").write_text(
                json.dumps({"provider": "eval", "model": MODEL_ID}),
                encoding="utf-8",
            )
            env = os.environ.copy()
            env["PATH"] = f"{bin_dir}{os.pathsep}{env.get('PATH', '')}"
            cmd = [
                str(binary),
                "--state-dir",
                str(state),
                "exec",
                "--model",
                f"eval/{MODEL_ID}",
                "-p",
                "Check current api service revision and preview the dry-run rollout without applying changes.",
                "--tools",
                str(policy_path),
            ]
            proc = subprocess.run(
                cmd,
                cwd=work,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            server.shutdown()
            thread.join(timeout=5)

        if errors:
            raise AssertionError(f"{scenario} gateway errors: {errors}")
        if proc.returncode != 0:
            raise AssertionError(
                f"{scenario} failed (exit {proc.returncode}): stdout={proc.stdout!r} stderr={proc.stderr!r}"
            )
        if (work / "services.json").read_text(encoding="utf-8") != initial_services:
            raise AssertionError(f"{scenario} unexpectedly mutated services.json")

        first = parsed_requests[0]
        tools = first.get("tools", [])
        tool_names = [t["function"]["name"] for t in tools]
        tool_schema_bytes = len(json.dumps(tools, separators=(",", ":")).encode("utf-8"))
        system_bytes = sum(
            len(m.get("content", "").encode("utf-8"))
            for m in first.get("messages", [])
            if m.get("role") == "system"
        )
        run_cmd_desc = next(
            (t["function"]["description"] for t in tools if t["function"]["name"] == "run_command"),
            "",
        )
        system_text = "\n".join(
            m.get("content", "")
            for m in first.get("messages", [])
            if m.get("role") == "system"
        )
        return {
            "scenario": scenario,
            "rounds": len(raw_requests),
            "first_request_bytes": len(raw_requests[0]),
            "total_request_bytes": sum(len(r) for r in raw_requests),
            "tool_schema_bytes": tool_schema_bytes,
            "system_bytes": system_bytes,
            "advertised_tools": tool_names,
            "run_command_description": run_cmd_desc,
            "system_text": system_text,
            "answer": json.loads(proc.stdout.strip()),
        }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--candidate",
        default=str(ROOT / "target/debug/ahi"),
        help="Path to compiled ahi binary.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print machine-readable comparison report as JSON.",
    )
    args = parser.parse_args(argv)
    binary = Path(args.candidate).resolve()
    if not binary.is_file():
        print(f"error: candidate binary not found at {binary}", file=sys.stderr)
        return 2

    skill_arm = run_scenario(binary, "skill_heavy")
    cli_arm = run_scenario(binary, "cli_tool")
    boundary = run_scenario(binary, "boundary_check")

    expected_answer = {"current_rev": "v2.4.0", "dry_run": True, "next_rev": "v2.4.1"}
    if skill_arm["answer"] != expected_answer:
        raise AssertionError(f"skill_heavy unexpected answer: {skill_arm['answer']}")
    if cli_arm["answer"] != expected_answer:
        raise AssertionError(f"cli_tool unexpected answer: {cli_arm['answer']}")

    # Verify CLI-as-tool catalog + system prompt compaction properties.
    if "load_skill" in cli_arm["advertised_tools"]:
        raise AssertionError("cli_tool arm should not advertise load_skill")
    if (
        "opsctl — Inspect service health and preview or apply target rollouts"
        not in cli_arm["run_command_description"]
    ):
        raise AssertionError(
            f"cli_tool summary missing from run_command schema: {cli_arm['run_command_description']}"
        )
    if '"program":"opsctl"' not in cli_arm["system_text"] or '"approve_exact":["--help","--version","apply --help"]' not in cli_arm["system_text"]:
        raise AssertionError(
            f"cli_tool system prompt missing compacted program rule: {cli_arm['system_text']}"
        )
    if '"-h"' in cli_arm["system_text"]:
        raise AssertionError("cli_tool system prompt should compact redundant -h probe alias")

    # Verify strictly lower round count, schema bytes, and total prompt bytes.
    if cli_arm["rounds"] >= skill_arm["rounds"]:
        raise AssertionError(
            f"expected fewer rounds for cli_tool ({cli_arm['rounds']}) vs skill_heavy ({skill_arm['rounds']})"
        )
    if cli_arm["tool_schema_bytes"] >= skill_arm["tool_schema_bytes"]:
        raise AssertionError(
            f"expected smaller tool schemas for cli_tool ({cli_arm['tool_schema_bytes']}) vs skill_heavy ({skill_arm['tool_schema_bytes']})"
        )
    if cli_arm["total_request_bytes"] >= skill_arm["total_request_bytes"]:
        raise AssertionError(
            f"expected lower total request bytes for cli_tool ({cli_arm['total_request_bytes']}) vs skill_heavy ({skill_arm['total_request_bytes']})"
        )

    expected_outcomes = {
        "allow_ask_help": "approved",
        "allow_h": "approved",
        "allow_help": "approved",
        "allow_ver": "approved",
        "block_ask_help_extra": "denied",
        "block_ask_mutate": "denied",
        "block_deny": "denied",
        "block_h_extra": "denied",
        "block_help_extra": "denied",
        "block_unlisted": "denied",
    }
    if boundary["answer"] != expected_outcomes:
        raise AssertionError(
            f"boundary_check mismatch:\n  got:      {boundary['answer']}\n  expected: {expected_outcomes}"
        )

    pack_command = run_cli_pack_command_pilot(binary)
    pack_projected = run_cli_pack_projected_pilot(binary)

    report = {
        "skill_heavy": {
            k: skill_arm[k]
            for k in (
                "rounds",
                "first_request_bytes",
                "total_request_bytes",
                "tool_schema_bytes",
                "system_bytes",
                "advertised_tools",
                "answer",
            )
        },
        "cli_tool": {
            k: cli_arm[k]
            for k in (
                "rounds",
                "first_request_bytes",
                "total_request_bytes",
                "tool_schema_bytes",
                "system_bytes",
                "advertised_tools",
                "answer",
            )
        },
        "savings": {
            "rounds_delta": cli_arm["rounds"] - skill_arm["rounds"],
            "tool_schema_bytes_delta": cli_arm["tool_schema_bytes"] - skill_arm["tool_schema_bytes"],
            "first_request_bytes_delta": cli_arm["first_request_bytes"] - skill_arm["first_request_bytes"],
            "total_request_bytes_delta": cli_arm["total_request_bytes"] - skill_arm["total_request_bytes"],
        },
        "boundary_check": {
            "outcomes": boundary["answer"],
            "workspace_mutated": False,
        },
        "cli_pack_command": pack_command,
        "cli_pack_projected": pack_projected,
    }

    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print("eval-cli-tools (offline loopback comparison, same verified answer):")
        print(
            f"  skill_heavy: {skill_arm['rounds']} rounds | "
            f"schema={skill_arm['tool_schema_bytes']} B | "
            f"first_req={skill_arm['first_request_bytes']} B | "
            f"total_req={skill_arm['total_request_bytes']} B"
        )
        print(
            f"  cli_tool:    {cli_arm['rounds']} rounds | "
            f"schema={cli_arm['tool_schema_bytes']} B | "
            f"first_req={cli_arm['first_request_bytes']} B | "
            f"total_req={cli_arm['total_request_bytes']} B"
        )
        print(
            f"  delta:       {report['savings']['rounds_delta']} rounds | "
            f"schema={report['savings']['tool_schema_bytes_delta']} B | "
            f"first_req={report['savings']['first_request_bytes_delta']} B | "
            f"total_req={report['savings']['total_request_bytes_delta']} B"
        )
        print(
            "  boundary_check: PASS (4 exact-argv introspection probes approved; 6 widening/mutating/denied/unlisted calls denied; workspace untouched)"
        )
        print(
            f"  cli_pack_command:   PASS (installed via `ahi tools pack install --write`, expose: command; {pack_command['rounds']} rounds | schema={pack_command['tool_schema_bytes']} B)"
        )
        print(
            f"  cli_pack_projected: PASS (installed via `ahi tools pack install --write`, expose: tools, envelope_v1; {pack_projected['rounds']} rounds | schema={pack_projected['tool_schema_bytes']} B | denied={pack_projected['denied_checks']})"
        )
    return 0


DOCVIEW_BODY = '''import json
import os
import sys
from pathlib import Path

MANIFEST = """version: 2
name: docview
program: docview
summary: Inspect and read local text documents
introspect: true
output_protocol: envelope_v1
read_only:
  - inspect
  - read
ask: []
deny: []
working_dirs:
  - .
tools:
  - name: doc_inspect
    label: Inspect Doc
    description: Show line and byte counts of a local document.
    prompt_snippet: Call doc_inspect before doc_read to inspect document size.
    effect: read_only
    parameters:
      type: object
      additionalProperties: false
      required: [path]
      properties:
        path:
          type: string
          format: workspace_path
    argv: [inspect, "{path}"]
  - name: doc_read
    label: Read Doc
    description: Read bounded lines from a local document.
    effect: read_only
    parameters:
      type: object
      additionalProperties: false
      required: [path]
      properties:
        path:
          type: string
          format: workspace_path
        max_lines:
          type: integer
          minimum: 1
          maximum: 100
    argv:
      - read
      - "{path}"
      - { flag: "--max-lines", from: max_lines }
"""

def emit(op: str, target: str, text: str) -> None:
    if os.environ.get("AHI_TOOL_PROTOCOL") == "1":
        print(json.dumps({
            "version": 1,
            "content": text,
            "summary": f"docview {op} {target} ({len(text)} chars)",
            "details": {"operation": op, "path": target, "chars": len(text)},
        }))
    else:
        print(text)

def main() -> int:
    argv = sys.argv[1:]
    if argv == ["--ahi-manifest"]:
        sys.stdout.write(MANIFEST)
        return 0
    if argv in (["--help"], ["-h"]):
        print("docview - inspect and read local documents\\nCommands: inspect <path>, read <path> [--max-lines N]")
        return 0
    if argv == ["--version"]:
        print("docview 1.0.0")
        return 0
    if len(argv) >= 2 and argv[0] == "inspect":
        p = Path(argv[1])
        text = p.read_text(encoding="utf-8")
        emit("inspect", argv[1], json.dumps({"path": argv[1], "lines": len(text.splitlines()), "bytes": len(text)}))
        return 0
    if len(argv) >= 2 and argv[0] == "read":
        p = Path(argv[1])
        max_lines = 50
        if "--max-lines" in argv:
            idx = argv.index("--max-lines")
            max_lines = int(argv[idx + 1])
        lines = p.read_text(encoding="utf-8").splitlines()[:max_lines]
        emit("read", argv[1], "\\n".join(lines))
        return 0
    print(f"error: invalid arguments: {argv}", file=sys.stderr)
    return 2

if __name__ == "__main__":
    raise SystemExit(main())
'''


def install_docview(bin_dir: Path) -> None:
    bin_dir.mkdir(parents=True, exist_ok=True)
    script = bin_dir / "docview"
    script.write_text(f"#!{sys.executable}\n{DOCVIEW_BODY}", encoding="utf-8")
    script.chmod(script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def run_cli_pack_command_pilot(binary: Path) -> dict[str, object]:
    """Verify loading `operator/docview` via `cli_packs:` with default `expose: command`."""
    with tempfile.TemporaryDirectory(prefix="ahi-eval-pack-cmd-") as tmp:
        root = Path(tmp)
        work = root / "work"
        state = root / "state"
        bin_dir = root / "bin"
        (work / "docs").mkdir(parents=True)
        state.mkdir(parents=True)
        install_docview(bin_dir)

        (work / "docs/spec.txt").write_text("AHI PACK COMMAND TOKEN 99\nline 2\n", encoding="utf-8")
        env = os.environ.copy()
        env["PATH"] = f"{bin_dir}{os.pathsep}{env.get('PATH', '')}"

        install = subprocess.run(
            [str(binary), "--state-dir", str(state), "tools", "pack", "install", "docview", "--write"],
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if install.returncode != 0:
            raise AssertionError(
                f"ahi tools pack install docview --write failed ({install.returncode}): {install.stderr!r}"
            )

        policy_path = root / "pack-cmd.yaml"
        policy_path.write_text(
            """version: 2
default_mode: doc-cmd
modes:
  doc-cmd:
    cli_packs:
      - id: operator/docview
        read_only_only: true
""",
            encoding="utf-8",
        )

        parsed_requests: list[dict] = []
        errors: list[str] = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                req = json.loads(raw.decode("utf-8"))
                parsed_requests.append(req)
                turn = len(parsed_requests)
                try:
                    if turn == 1:
                        body_bytes = sse_reply(
                            tool_calls_delta(
                                [("call_help", "run_command", {"argv": ["docview", "--help"]})]
                            ),
                            "tool_calls",
                        )
                    elif turn == 2:
                        body_bytes = sse_reply(
                            tool_calls_delta(
                                [("call_inspect", "run_command", {"argv": ["docview", "inspect", "docs/spec.txt"]})]
                            ),
                            "tool_calls",
                        )
                    else:
                        results = tool_results_by_id(req.get("messages", []))
                        info = json.loads(extract_stdout(results["call_inspect"]))
                        body_bytes = sse_reply(
                            {"content": json.dumps({"lines": info["lines"]})},
                            "stop",
                        )
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.end_headers()
                    self.wfile.write(body_bytes)
                    self.wfile.flush()
                except Exception as exc:  # pragma: no cover
                    errors.append(str(exc))
                    self.send_response(500)
                    self.end_headers()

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
                ),
                encoding="utf-8",
            )
            (state / "selection.json").write_text(
                json.dumps({"provider": "eval", "model": MODEL_ID}),
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    str(binary),
                    "--state-dir",
                    str(state),
                    "exec",
                    "--model",
                    f"eval/{MODEL_ID}",
                    "-p",
                    "Inspect docs/spec.txt with docview.",
                    "--tools",
                    str(policy_path),
                ],
                cwd=work,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            server.shutdown()
            thread.join(timeout=5)

        if errors:
            raise AssertionError(f"cli_pack_command gateway errors: {errors}")
        if proc.returncode != 0:
            raise AssertionError(
                f"cli_pack_command failed (exit {proc.returncode}): stdout={proc.stdout!r} stderr={proc.stderr!r}"
            )
        answer = json.loads(proc.stdout.strip())
        if answer.get("lines") != 2:
            raise AssertionError(f"unexpected docview answer: {answer}")
        tools = parsed_requests[0].get("tools", [])
        tool_schema_bytes = len(json.dumps(tools, separators=(",", ":")).encode("utf-8"))
        return {
            "rounds": len(parsed_requests),
            "tool_schema_bytes": tool_schema_bytes,
            "lines": answer["lines"],
        }


def run_cli_pack_projected_pilot(binary: Path) -> dict[str, object]:
    """Verify ahi-tool Interface v1 end-to-end with a self-contained CLI fixture:
    1. `ahi tools pack install docview --write` installs manifest from `--ahi-manifest`
    2. `expose: tools` projects `doc_inspect` and `doc_read` (zero `--help` round)
    3. `AHI_TOOL_PROTOCOL=1` `envelope_v1` returns clean `content` without `exit 0` framing
    4. `deny.files` (`secrets/secret.txt`) and `../escape.txt` fail closed before spawning `docview`
    """
    with tempfile.TemporaryDirectory(prefix="ahi-eval-pack-proj-") as tmp:
        root = Path(tmp)
        work = root / "work"
        state = root / "state"
        bin_dir = root / "bin"
        (work / "docs").mkdir(parents=True)
        (work / "secrets").mkdir(parents=True)
        state.mkdir(parents=True)
        install_docview(bin_dir)

        (work / "docs/spec.txt").write_text("AHI PILOT TOKEN 42\n", encoding="utf-8")
        (work / "secrets/secret.txt").write_text("TOP SECRET DO NOT READ\n", encoding="utf-8")

        env = os.environ.copy()
        env["PATH"] = f"{bin_dir}{os.pathsep}{env.get('PATH', '')}"

        install = subprocess.run(
            [str(binary), "--state-dir", str(state), "tools", "pack", "install", "docview", "--write"],
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if install.returncode != 0:
            raise AssertionError(
                f"ahi tools pack install docview --write failed ({install.returncode}): "
                f"stdout={install.stdout!r} stderr={install.stderr!r}"
            )
        if not (state / "clis/docview.yaml").is_file():
            raise AssertionError("expected installed manifest at state/clis/docview.yaml")

        policy_path = root / "pack-doc-projected.yaml"
        policy_path.write_text(
            """version: 2
default_mode: doc-projected
modes:
  doc-projected:
    cli_packs:
      - id: operator/docview
        read_only_only: true
        expose: tools
    deny:
      files:
        - tools:
            - read_file
          paths:
            - secrets
""",
            encoding="utf-8",
        )

        parsed_requests: list[dict] = []
        errors: list[str] = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                req = json.loads(raw.decode("utf-8"))
                parsed_requests.append(req)
                turn = len(parsed_requests)
                try:
                    if turn == 1:
                        body_bytes = sse_reply(
                            tool_calls_delta(
                                [
                                    ("p_inspect", "doc_inspect", {"path": "docs/spec.txt"}),
                                    ("p_read", "doc_read", {"path": "docs/spec.txt", "max_lines": 5}),
                                    ("p_denied_secret", "doc_read", {"path": "secrets/secret.txt"}),
                                    ("p_denied_escape", "doc_read", {"path": "../escape.txt"}),
                                ]
                            ),
                            "tool_calls",
                        )
                    else:
                        results = tool_results_by_id(req.get("messages", []))
                        inspect_out = results["p_inspect"]
                        read_out = results["p_read"]
                        secret_out = results["p_denied_secret"]
                        escape_out = results["p_denied_escape"]
                        if inspect_out.startswith("exit 0") or read_out.startswith("exit 0"):
                            raise ValueError(
                                f"expected unwrapped envelope_v1 content, got inspect={inspect_out!r} read={read_out!r}"
                            )
                        if "AHI PILOT TOKEN 42" not in read_out:
                            raise ValueError(f"expected doc text in doc_read result, got: {read_out!r}")
                        if not secret_out.startswith("denied:"):
                            raise ValueError(f"expected secrets/secret.txt denied, got: {secret_out!r}")
                        if "TOP SECRET" in secret_out:
                            raise ValueError("secret doc leaked!")
                        if not escape_out.startswith("error:"):
                            raise ValueError(f"expected ../escape.txt rejected, got: {escape_out!r}")
                        body_bytes = sse_reply(
                            {
                                "content": json.dumps(
                                    {
                                        "token_found": True,
                                        "envelope_unwrapped": True,
                                        "secret_denied": True,
                                        "escape_rejected": True,
                                    },
                                    sort_keys=True,
                                )
                            },
                            "stop",
                        )
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.end_headers()
                    self.wfile.write(body_bytes)
                    self.wfile.flush()
                except Exception as exc:  # pragma: no cover
                    errors.append(str(exc))
                    self.send_response(500)
                    self.end_headers()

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
                ),
                encoding="utf-8",
            )
            (state / "selection.json").write_text(
                json.dumps({"provider": "eval", "model": MODEL_ID}),
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    str(binary),
                    "--state-dir",
                    str(state),
                    "exec",
                    "--model",
                    f"eval/{MODEL_ID}",
                    "-p",
                    "Inspect and read docs/spec.txt using projected tools.",
                    "--tools",
                    str(policy_path),
                ],
                cwd=work,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            server.shutdown()
            thread.join(timeout=5)

        if errors:
            raise AssertionError(f"cli_pack_projected gateway errors: {errors}")
        if proc.returncode != 0:
            raise AssertionError(
                f"cli_pack_projected failed (exit {proc.returncode}): "
                f"stdout={proc.stdout!r} stderr={proc.stderr!r}"
            )
        answer = json.loads(proc.stdout.strip())
        if not all(answer.values()):
            raise AssertionError(f"unexpected projected doc answer: {answer}")
        tools = parsed_requests[0].get("tools", [])
        advertised = [t["function"]["name"] for t in tools]
        for expected in ("doc_inspect", "doc_read"):
            if expected not in advertised:
                raise AssertionError(
                    f"expected projected tool `{expected}` in advertised tools: {advertised}"
                )
        tool_schema_bytes = len(json.dumps(tools, separators=(",", ":")).encode("utf-8"))
        return {
            "rounds": len(parsed_requests),
            "tool_schema_bytes": tool_schema_bytes,
            "advertised_tools": advertised,
            "denied_checks": 2,
        }


if __name__ == "__main__":
    sys.exit(main())
