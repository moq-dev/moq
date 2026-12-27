#!/usr/bin/env python3
"""Check registry metadata and README links for published packages."""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MISSING_README_ALLOWLIST = {"moq-audio", "moq-hls", "moq-json", "moq-stats", "moq-watch", "moq-webrtc"}
GENERIC_DESCRIPTIONS = {"Media over QUIC"}
RELATIVE_LINK = re.compile(r"\]\(\s*(?!https?://|mailto:|#|<)[^)]+\)")
BLOB_IMAGE = re.compile(r'<img\b[^>]*\bsrc=["\']https?://github\.com/[^"\']*/blob/', re.I)


def fail(message: str) -> None:
    print(f"verify-registry: {message}", file=sys.stderr)
    sys.exit(1)


def check_readme(path: Path, package: str) -> None:
    text = path.read_text()
    if RELATIVE_LINK.search(text):
        fail(f"{package}: {path} contains a relative Markdown link")
    if BLOB_IMAGE.search(text):
        fail(f"{package}: {path} contains a GitHub blob image URL")


def main() -> None:
    for manifest in sorted((ROOT / "rs").rglob("Cargo.toml")):
        text = manifest.read_text()
        match = re.search(r"(?ms)^\[package\]\n(.*?)(?=^\[|\Z)", text)
        if not match:
            continue
        table = match.group(1)
        name_match = re.search(r'^name\s*=\s*"([^"]+)"', table, re.M)
        name = name_match.group(1) if name_match else None
        if not name or re.search(r"^publish\s*=\s*false", table, re.M):
            continue
        values = {
            key: (
                re.search(rf"^{key}\s*=\s*(.+)$", table, re.M).group(1).strip()
                if re.search(rf"^{key}\s*=\s*(.+)$", table, re.M)
                else ""
            )
            for key in ("description", "homepage", "keywords", "readme")
        }
        for key in ("description", "homepage", "keywords"):
            if not values[key] or values[key] in ('""', "[]"):
                fail(f"{name}: missing non-empty package.{key}")
        description = values["description"].strip('"')
        if description in GENERIC_DESCRIPTIONS:
            fail(f"{name}: generic package.description")
        readme_name = values["readme"].strip('"') if values["readme"] else "README.md"
        readme = manifest.parent / readme_name
        if not readme.is_file():
            if name in MISSING_README_ALLOWLIST:
                continue
            fail(f"{name}: missing {readme}")
        check_readme(readme, name)

    sdk_readmes = [
        ROOT / "swift/README.md",
        ROOT / "kt/README.md",
        ROOT / "go/wrapper/README.md",
        ROOT / "cpp/moq/README.md",
        ROOT / "c/moq/README.md",
    ]
    for readme in sdk_readmes:
        if readme.is_file():
            check_readme(readme, str(readme))
    print("verify-registry: ok")


if __name__ == "__main__":
    main()
