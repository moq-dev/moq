#!/usr/bin/env python3
"""Generate notices/<crate>.txt, the THIRD-PARTY-NOTICES each native artifact ships.

MIT, BSD, and ISC require a binary redistribution to carry each crate's copyright and
license text. Each file holds the license files of every third-party crate `cargo tree`
links into that workspace crate with all features on any target, so one file covers
every build and platform of the artifact. Our own crates ship as LICENSE-MIT and
LICENSE-APACHE beside it; the third-party code they vendor adds its nested license
file. Under `MIT OR Apache-2.0` the other license is elected, so Apache-2.0's text
(which names no copyright holder) appears once, for the crates bound by it.

A linked crate published without license files fails the run, unless its upstream
text sits under notices/vendored/ (see VENDORED) or a license it may be used under
names no copyright holder (CANONICAL).

Usage: sh/notices.py [--check]
"""

import argparse
import json
import os
import re
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "notices"

# The workspace crates published as native artifacts, and what ships each.
ARTIFACTS = {
    "moq-ffi": "moq-ffi, the native library in the Python, Swift, Kotlin, Go, C, and C++ packages",
    "libmoq": "libmoq, the C library",
    "moq-gst": "moq-gst, the GStreamer plugin",
    "moq-cli": "moq, the command-line tool",
    "moq-relay": "moq-relay, the relay server",
    "moq-boy": "moq-boy, the emulator broadcaster",
}

# Crates published without their license files, mapped to the notices/vendored/
# directory holding the upstream text; its README.md records where each came from.
VENDORED = {
    "block2": "objc2",
    "cookie-factory": "cookie-factory",
    "dispatch": "dispatch",
    "ebml-iterable-specification": "ebml-iterable",
    "hex-slice": "hex-slice",
    "keyed_priority_queue": "keyed_priority_queue",
    "objc-sys": "objc2",
    "objc2": "objc2",
    "objc2-app-kit": "objc2",
    "objc2-encode": "objc2",
    "objc2-ui-kit": "objc2",
    "openh264": "openh264",
    "sonora-aec3": "sonora",
}

# Licenses whose text names no copyright holder, so a crate shipping no license file
# is still covered by one copy of it.
CANONICAL = {
    "Apache-2.0": ROOT / "LICENSE-APACHE",
    "MPL-2.0": OUT / "MPL-2.0.txt",
}

LICENSE_NAME = re.compile(r"^(licen[cs]e|copying|copyright|notice|patents)", re.IGNORECASE)
# Fixtures and examples ship nothing, and may hold other projects' license files.
SKIP_DIRS = {".git", "target", "tests", "test", "testdata", "test_data", "benches", "examples", "fuzz"}
RULE = "=" * 80


def cargo(*args: str) -> str:
    return subprocess.run(["cargo", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def linked(crate: str) -> set[tuple[str, str]]:
    """The (name, version) of every crate `crate` links with any feature on any target."""
    out = cargo(
        "tree",
        "--locked",
        f"--package={crate}",
        "--all-features",
        "--target=all",
        # Build dependencies and proc macros run at build time and ship nothing.
        "--edges=normal,no-proc-macro",
        "--prefix=none",
        "--format={p}",
    )
    found = set()
    for line in out.splitlines():
        name, version = line.split()[:2]
        found.add((name, version.removeprefix("v")))
    return found


def license_files(directory: Path) -> list[Path]:
    files = []
    for parent, dirs, names in os.walk(directory):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        files += [Path(parent) / name for name in sorted(names) if LICENSE_NAME.match(name)]
    return files


def alternatives(expression: str) -> list[set[str]]:
    """The license sets an SPDX expression allows, one per top-level OR choice.

    Nested choices count as all required, which can only keep more text.
    """
    choices = []
    for choice in re.split(r"\s+OR\s+(?![^()]*\))", expression.replace("/", " OR ")):
        choices.append({p.strip("() ") for p in re.split(r"\s+(?:AND|OR|WITH)\s+", choice) if p.strip("() ")})
    return [c for c in choices if c]


def read(path: Path) -> str:
    text = path.read_bytes().decode("utf-8", errors="replace").replace("\r\n", "\n").replace("\r", "\n")
    return "\n".join(line.rstrip() for line in text.strip("\n").split("\n")) + "\n"


def apache_terms(text: str) -> str:
    """Apache-2.0's terms with whitespace collapsed, or "" when the text is not Apache-2.0."""
    words = " ".join(text.split())
    start = words.find("TERMS AND CONDITIONS FOR USE, REPRODUCTION")
    end = words.find("END OF TERMS AND CONDITIONS")
    return words[start:end] if "Apache License" in text[:200] and 0 <= start < end else ""


def canonical_apache(text: str) -> bool:
    """Whether the text is Apache-2.0 itself, its appendix template left unfilled."""
    appendix = " ".join(text.split()).partition("END OF TERMS AND CONDITIONS")[2]
    filled = appendix and not re.search(r"[\[{]yyyy[\]}]", appendix)
    return not filled and apache_terms(text) == apache_terms(read(CANONICAL["Apache-2.0"]))


def notices(crate: str, packages: dict, workspace: set[str], used: set[str]) -> tuple[str, list[str]]:
    texts: dict[str, set[str]] = defaultdict(set)
    canonical: dict[str, set[str]] = defaultdict(set)
    missing = []
    for name, version in sorted(linked(crate)):
        for package in packages[(name, version)]:
            directory = Path(package["manifest_path"]).parent
            files = license_files(directory)
            if package["id"] in workspace:
                # Ours, under LICENSE-MIT and LICENSE-APACHE; only vendored code adds a notice.
                files = [f for f in files if f.parent != directory]
                if not files:
                    continue
            if package.get("license_file"):
                files.append(directory / package["license_file"])
            if not files and name in VENDORED:
                used.add(name)
                files = license_files(OUT / "vendored" / VENDORED[name])
            choices = alternatives(package["license"] or "")
            if not files:
                choice = next((c for c in choices if c <= CANONICAL.keys()), None)
                if choice is None:
                    missing.append(f"{name} {version} ({package['license']})")
                for license in choice or ():
                    canonical[license].add(name)
                continue

            found = [read(path) for path in dict.fromkeys(files)]
            # A crate that may be used without Apache-2.0 needs no copy of it, as long
            # as it ships the other license's text.
            if any("Apache-2.0" not in c for c in choices) and not all(apache_terms(t) for t in found):
                found = [t for t in found if not apache_terms(t)]
            for text in found:
                if canonical_apache(text):
                    canonical["Apache-2.0"].add(name)
                else:
                    texts[text].add(name)

    out = [
        f"Third-party notices for {ARTIFACTS[crate]}.\n"
        "Generated by sh/notices.py from the crates it links; do not edit.\n\n"
        "It is licensed under MIT or Apache-2.0 (LICENSE-MIT, LICENSE-APACHE) and includes\n"
        "the third-party code below, each section naming the crates under that text.\n"
    ]
    sections = [(sorted(names), text) for text, names in texts.items()]
    sections += [(sorted(names), read(CANONICAL[license])) for license, names in canonical.items()]
    for names, text in sorted(sections):
        out.append(f"\n{RULE}\n{', '.join(names)}\n{RULE}\n\n{text}")
    return "".join(out), missing


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", action="store_true", help="fail when a committed file is stale")
    args = parser.parse_args()

    metadata = json.loads(cargo("metadata", "--locked", "--format-version=1", "--all-features"))
    packages: dict[tuple[str, str], list] = defaultdict(list)
    for package in metadata["packages"]:
        packages[(package["name"], package["version"])].append(package)
    workspace = set(metadata["workspace_members"])

    failed = False
    used: set[str] = set()
    for crate in ARTIFACTS:
        text, missing = notices(crate, packages, workspace, used)
        for entry in missing:
            print(
                f"error: {crate} links {entry}, published without a license file; "
                "add its upstream text under notices/vendored/ and to VENDORED in sh/notices.py",
                file=sys.stderr,
            )
            failed = True
        path = OUT / f"{crate}.txt"
        if args.check:
            if not path.exists() or path.read_text() != text:
                print(f"error: {path.relative_to(ROOT)} is stale; run sh/notices.py", file=sys.stderr)
                failed = True
        elif not missing:
            path.write_text(text)

    for name in sorted(VENDORED.keys() - used):
        print(f"error: no artifact links {name} without its license files; drop it from VENDORED", file=sys.stderr)
        failed = True
    for directory in sorted((OUT / "vendored").iterdir()):
        if directory.is_dir() and directory.name not in VENDORED.values():
            print(f"error: VENDORED in sh/notices.py names no crate for {directory}", file=sys.stderr)
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
