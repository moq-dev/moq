#!/usr/bin/env python3
"""Generate notices/<crate>.txt, the THIRD-PARTY-NOTICES each native artifact ships.

MIT, BSD, and ISC require a binary redistribution to carry each crate's copyright and
license text. Each file holds the license and notice files of every crate `cargo tree`
links into that workspace crate with any feature on any target, so one file covers
every possible build of the artifact. Our own crates' license files are left out where
they match LICENSE-MIT or LICENSE-APACHE, which ship beside it; a different one, such
as a fork's or vendored code's, is kept. Identical texts appear once.

A linked crate published without license files fails the run, unless notices/vendored/
holds that version's upstream text (VENDORED) or a license it may be used under names
no copyright holder (CANONICAL), whose text is then included once.

Usage: sh/notices.py [--check]
       sh/notices.py --root DIR --crate CRATE --output FILE

The second form writes one crate's notices for another checkout of this workspace, such
as a release tag whose prebuilt library a package ships.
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

# Crate versions published without their license files, mapped to the notices/vendored/
# directory holding the upstream text; its README.md records where each came from.
# Bound to the version, so a bump rechecks whether the new release ships its own.
VENDORED = {
    "block2 0.5.1": "objc2",
    "block2 0.6.2": "objc2",
    "cookie-factory 0.3.3": "cookie-factory",
    "dispatch 0.2.0": "dispatch",
    "ebml-iterable-specification 0.4.0": "ebml-iterable",
    "hex-slice 0.1.4": "hex-slice",
    "keyed_priority_queue 0.4.2": "keyed_priority_queue",
    "objc-sys 0.3.5": "objc2",
    "objc2 0.5.2": "objc2",
    "objc2 0.6.5": "objc2",
    "objc2-app-kit 0.2.2": "objc2",
    "objc2-encode 4.1.0": "objc2",
    "objc2-foundation 0.2.2": "objc2",
    "objc2-foundation 0.3.2": "objc2",
    "objc2-ui-kit 0.2.2": "objc2",
    "openh264 0.9.10": "openh264",
    "sonora-aec3 0.3.0": "sonora",
}

# Licenses whose text names no copyright holder, so one copy covers a crate that ships
# none and may be used under it alone.
CANONICAL = {
    "Apache-2.0": ROOT / "LICENSE-APACHE",
    "MPL-2.0": OUT / "MPL-2.0.txt",
}

# LICENSE, LICENSE-MIT, LICENSE.libva, COPYING.txt, NOTICE, PATENTS, ... but not
# copying.rs or licensee.rs, which are source.
LICENSE_NAME = re.compile(r"^(licen[cs]e|copying|copyright|notice|patents)([-._][^/]*)?$", re.IGNORECASE)
SOURCE = {".rs", ".c", ".h", ".cc", ".cpp", ".hpp", ".py", ".toml", ".json", ".yml", ".yaml", ".sh", ".js", ".ts"}
# Fixtures and examples ship nothing, and may hold other projects' license files.
SKIP_DIRS = {".git", "target", "tests", "test", "testdata", "test_data", "benches", "examples", "fuzz"}
RULE = "=" * 80


# The Cargo workspace whose crates are read: this checkout, or --root's.
workspace_root = ROOT


def cargo(*args: str) -> str:
    return subprocess.run(["cargo", *args], cwd=workspace_root, check=True, capture_output=True, text=True).stdout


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
        files += [
            Path(parent) / name
            for name in sorted(names)
            if LICENSE_NAME.match(name) and Path(name).suffix.lower() not in SOURCE
        ]
    return files


def canonical_choice(expression: str) -> str | None:
    """The CANONICAL license a flat `A OR B` expression lets the crate be used under alone."""
    if "(" in expression or " AND " in expression or " WITH " in expression:
        return None
    choices = [c.strip() for c in re.split(r"\s+OR\s+|/", expression)]
    return next((c for c in choices if c in CANONICAL), None)


def read(path: Path) -> str:
    text = path.read_bytes().decode("utf-8", errors="replace").replace("\r\n", "\n").replace("\r", "\n")
    return "\n".join(line.rstrip() for line in text.strip("\n").split("\n")) + "\n"


def words(text: str) -> str:
    return " ".join(text.split())


def canonical_apache(text: str) -> bool:
    """Whether the text is Apache-2.0 itself, up to whitespace, its appendix template unfilled.

    Such a copy names no copyright holder, so the one copy of LICENSE-APACHE stands for it.
    """
    canonical = words(read(CANONICAL["Apache-2.0"]))
    start = "TERMS AND CONDITIONS FOR USE, REPRODUCTION"
    end = "END OF TERMS AND CONDITIONS"
    text = words(text)
    if not text.startswith("Apache License") or start not in text or end not in text:
        return False
    terms = text[text.index(start) : text.index(end)]
    appendix = text.partition(end)[2]
    filled = appendix and not re.search(r"[\[{]yyyy[\]}]", appendix)
    return not filled and terms == canonical[canonical.index(start) : canonical.index(end)]


def notices(crate: str, packages: dict, workspace: set[str], used: set[str]) -> tuple[str, list[str]]:
    ours = {words(read(ROOT / "LICENSE-MIT")), words(read(ROOT / "LICENSE-APACHE"))}
    texts: dict[str, set[str]] = defaultdict(set)
    canonical: dict[str, set[str]] = defaultdict(set)
    missing = []
    for name, version in sorted(linked(crate)):
        for package in packages[(name, version)]:
            directory = Path(package["manifest_path"]).parent
            files = license_files(directory)
            if package.get("license_file"):
                files.append(directory / package["license_file"])
            key = f"{name} {version}"
            if not files and key in VENDORED:
                used.add(key)
                files = license_files(OUT / "vendored" / VENDORED[key])
            found = [read(path) for path in dict.fromkeys(files)]
            if package["id"] in workspace:
                found = [text for text in found if words(text) not in ours and not canonical_apache(text)]
                if not found:
                    continue
            if not found:
                license = canonical_choice(package["license"] or "")
                if license is None:
                    missing.append(f"{key} ({package['license']})")
                else:
                    canonical[license].add(name)
                continue
            for text in found:
                if canonical_apache(text):
                    canonical["Apache-2.0"].add(name)
                else:
                    texts[text].add(name)

    out = [
        f"Third-party notices for {ARTIFACTS[crate]}.\n"
        "Generated by sh/notices.py from the crates any of its builds may link; do not edit.\n\n"
        "It is licensed under MIT or Apache-2.0 (LICENSE-MIT, LICENSE-APACHE) and includes\n"
        "the code below, each section naming the crates that ship that text.\n"
    ]
    sections = [(sorted(names), text) for text, names in texts.items()]
    sections += [(sorted(names), read(CANONICAL[license])) for license, names in canonical.items()]
    for names, text in sorted(sections):
        out.append(f"\n{RULE}\n{', '.join(names)}\n{RULE}\n\n{text}")
    return "".join(out), missing


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", action="store_true", help="fail when a committed file is stale")
    parser.add_argument("--root", type=Path, help="the workspace to read instead of this checkout")
    parser.add_argument("--crate", choices=ARTIFACTS, help="write only this crate's notices, to --output")
    parser.add_argument("--output", type=Path, help="where --crate's notices go")
    args = parser.parse_args()
    if bool(args.crate) != bool(args.output) or (args.crate and args.check) or (args.root and not args.crate):
        parser.error("--crate and --output go together, with an optional --root, and without --check")

    global workspace_root
    workspace_root = (args.root or ROOT).resolve()
    metadata = json.loads(cargo("metadata", "--locked", "--format-version=1", "--all-features"))
    packages: dict[tuple[str, str], list] = defaultdict(list)
    for package in metadata["packages"]:
        packages[(package["name"], package["version"])].append(package)
    workspace = set(metadata["workspace_members"])

    used: set[str] = set()
    if args.crate:
        text, missing = notices(args.crate, packages, workspace, used)
        for entry in missing:
            print(f"error: {args.crate} links {entry}, published without a license file", file=sys.stderr)
        if missing:
            return 1
        args.output.write_text(text)
        return 0

    failed = False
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

    for key in sorted(VENDORED.keys() - used):
        print(f"error: no artifact links {key} without its license files; drop it from VENDORED", file=sys.stderr)
        failed = True
    for directory in sorted((OUT / "vendored").iterdir()):
        if directory.is_dir() and directory.name not in VENDORED.values():
            print(f"error: VENDORED in sh/notices.py names no crate for {directory}", file=sys.stderr)
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
