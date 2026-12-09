#!/usr/bin/env python3
"""Verify relative markdown links and repo-relative doc references in docs/ and .agents/skills/."""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCAN_DIRS = [ROOT / "docs", ROOT / "specs", ROOT / ".agents" / "skills"]
SCAN_FILES = [ROOT / "AGENTS.md"]

MD_LINK_RE = re.compile(r"(?<!!)\[[^\]]+\]\(([^)\s]+)\)")
BACKTICK_DOC_RE = re.compile(r"`(docs/[A-Za-z0-9_./-]+\.md(?:#[A-Za-z0-9_-]+)?)`")


def strip_fenced_code(text: str) -> str:
    out: list[str] = []
    in_fence = False
    for line in text.splitlines():
        if line.lstrip().startswith(("```", "~~~")):
            in_fence = not in_fence
            out.append("")
            continue
        out.append("" if in_fence else line)
    return "\n".join(out)


def iter_markdown_files() -> list[pathlib.Path]:
    files: list[pathlib.Path] = []
    for path in SCAN_FILES:
        if path.is_file():
            files.append(path)
    for directory in SCAN_DIRS:
        if directory.is_dir():
            files.extend(sorted(directory.rglob("*.md")))
    return files


def check_file(path: pathlib.Path) -> list[str]:
    errors: list[str] = []
    rel = path.relative_to(ROOT).as_posix()
    text = strip_fenced_code(path.read_text(encoding="utf-8"))

    for lineno, line in enumerate(text.splitlines(), 1):
        for match in MD_LINK_RE.finditer(line):
            target = match.group(1)
            if target.startswith(("http://", "https://", "mailto:", "#")):
                continue
            file_part = target.split("#", 1)[0]
            if not file_part:
                continue
            resolved = (path.parent / file_part).resolve()
            if not resolved.exists():
                errors.append(f"{rel}:{lineno}: broken link `{target}`")

        for match in BACKTICK_DOC_RE.finditer(line):
            ref = match.group(1)
            file_part = ref.split("#", 1)[0]
            resolved = (ROOT / file_part).resolve()
            if not resolved.exists():
                errors.append(f"{rel}:{lineno}: missing referenced doc `{ref}`")

    return errors


def main() -> int:
    errors: list[str] = []
    files = iter_markdown_files()
    for path in files:
        errors.extend(check_file(path))
    if errors:
        print("Broken documentation/skill references found:", file=sys.stderr)
        for err in errors:
            print(f"  {err}", file=sys.stderr)
        return 1
    print(f"check-doc-links: checked {len(files)} markdown files, 0 broken references")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
