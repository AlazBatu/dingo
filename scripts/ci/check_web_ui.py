#!/usr/bin/env python3
"""Static checks for the embedded single-file Web UI used by CI."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

DEFAULT_HTML = Path("crates/dingo-cli/src/web/index.html")


def check_html(path: Path) -> list[str]:
    if not path.is_file():
        return [f"Web UI file not found: {path}"]
    text = path.read_text(encoding="utf-8")
    errors: list[str] = []
    if "innerHTML" in text:
        errors.append(f"{path}: innerHTML must not be used")
    if "<title>Dingo</title>" not in text:
        errors.append(f"{path}: expected <title>Dingo</title>")
    if "<script>" not in text or "</script>" not in text:
        errors.append(f"{path}: expected inline script")
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--html", default=str(DEFAULT_HTML))
    args = parser.parse_args(argv)
    errors = check_html(Path(args.html))
    if errors:
        for error in errors:
            print(f"error: {error}", file=sys.stderr)
        return 1
    print(f"Web UI static checks passed: {args.html}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
