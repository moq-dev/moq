#!/usr/bin/env python3
"""Generate the THIRD-PARTY-NOTICES a native artifact ships, from the crates it links.

MIT, BSD, and ISC require a binary redistribution to carry each crate's copyright and
license text, so every package step generates the notices of exactly the crates its
build links, and fails when one has no license text:

  generate  the crates `cargo tree` resolves for a crate, targets, and features
            (--ref reads a release tag's tree instead, for a prebuilt input of it)
  dirs      the crates a Nix build links, from a JSON list of their sources
  merge     the union of several notices, for a package shipping several targets
  collect   the union of the notices staged beside each target's prebuilt library,
            generating them from --ref for a library staged before it shipped any
  check     every artifact with all features on every target, so a pull request
            learns of a crate without license text before a release does

Each crate contributes its primary license text (a LICENSE, COPYING, or COPYRIGHT file
at its root, or its manifest's license-file), plus supplemental notices: NOTICE and
PATENTS files, license files of code it vendors in subdirectories, and SUPPLEMENTS.
A crate without primary text fails, unless VENDORED holds that version's upstream text
or its flat `A OR B` expression offers a license naming no copyright holder
(CANONICAL), whose one copy then covers it. Our own crates' license text matches
LICENSE-MIT or LICENSE-APACHE, which the header names, so only their other texts
(such as a fork's) are included.
"""

import argparse
import io
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / "notices"

# The workspace crates published as native artifacts, and what ships each.
ARTIFACTS = {
    "moq-ffi": "moq-ffi, the native library in the Python, Swift, Kotlin, Go, C, and C++ packages",
    "libmoq": "libmoq, the C library",
    "moq-gst": "moq-gst, the GStreamer plugin",
    "moq-cli": "moq, the command-line tool",
    "moq-relay": "moq-relay, the relay server",
    "moq-boy": "moq-boy, the emulator broadcaster",
}

# Crates published without their primary license text: the notices/vendored/ directory
# holding the upstream text, and the versions it was verified against (its README.md
# records where each came from). A version not listed fails until someone checks it.
VENDORED = {
    "block2": ("objc2", {"0.5.1", "0.6.2"}),
    "cookie-factory": ("cookie-factory", {"0.3.3"}),
    "dispatch": ("dispatch", {"0.2.0"}),
    "ebml-iterable-specification": ("ebml-iterable", {"0.4.0"}),
    "hex-slice": ("hex-slice", {"0.1.4"}),
    "keyed_priority_queue": ("keyed_priority_queue", {"0.4.2"}),
    "objc-sys": ("objc2", {"0.3.5"}),
    "objc2": ("objc2", {"0.5.2", "0.6.5"}),
    "objc2-app-kit": ("objc2", {"0.2.2"}),
    "objc2-encode": ("objc2", {"4.1.0"}),
    "objc2-foundation": ("objc2", {"0.2.2", "0.3.2"}),
    "objc2-ui-kit": ("objc2", {"0.2.2", "0.3.2"}),
    "openh264": ("openh264", {"0.9.10"}),
    "openh264-sys2": ("openh264", {"0.9.10"}),
    "sonora-aec3": ("sonora", {"0.3.0"}),
    "usage-argv": ("usage", {"7.4.1", "7.5.0"}),
    "usage-config": ("usage", {"7.4.1", "7.5.0"}),
    "usage-rs": ("usage", {"7.4.1", "7.5.0"}),
}

# Source files carrying their own license, beyond the crate's: the notices/supplements/
# directory holding that header's text, and the versions it was verified against.
SUPPLEMENTS = {
    "futures-channel": ("futures-channel", {"0.3.34"}),
    "rustls-webpki": ("rustls-webpki", {"0.103.17"}),
}

# Licenses whose text names no copyright holder, so one copy covers a crate that ships
# none and may be used under it alone.
CANONICAL = {
    "Apache-2.0": ROOT / "LICENSE-APACHE",
    "MPL-2.0": DATA / "MPL-2.0.txt",
}

PRIMARY = re.compile(r"^(licen[cs]e|copying|copyright|unlicense)([-._][^/]*)?$", re.IGNORECASE)
SUPPLEMENTAL = re.compile(r"^(notice|patents)([-._][^/]*)?$", re.IGNORECASE)
# copying.rs and licensee.rs are source, not license text.
SOURCE = {".rs", ".c", ".h", ".cc", ".cpp", ".hpp", ".py", ".toml", ".json", ".yml", ".yaml", ".sh", ".js", ".ts"}
# Fixtures and examples ship nothing, and may hold other projects' license files.
SKIP_DIRS = {".git", "target", "tests", "test", "testdata", "test_data", "benches", "examples", "fuzz"}
RULE = "=" * 80
SECTION = re.compile(rf"\n{RULE}\n(.+)\n{RULE}\n\n")


@dataclass
class Crate:
    name: str
    version: str
    license: str
    directory: Path
    local: bool
    license_file: str | None = None


class MissingText(Exception):
    pass


def run(*args, cwd: Path = ROOT) -> str:
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True, encoding="utf-8").stdout


def read(path: Path) -> str:
    text = path.read_bytes().decode("utf-8", errors="replace").replace("\r\n", "\n").replace("\r", "\n")
    return "\n".join(line.rstrip() for line in text.strip("\n").split("\n")) + "\n"


def write(path: Path, text: str) -> None:
    # Bytes, so Windows writes neither its code page nor CRLF.
    path.write_bytes(text.encode("utf-8"))


def words(text: str) -> str:
    return " ".join(text.split())


def is_text(name: str, pattern: re.Pattern) -> bool:
    return bool(pattern.match(name)) and Path(name).suffix.lower() not in SOURCE


def license_files(directory: Path) -> tuple[list[Path], list[Path]]:
    """The crate's primary license files, and its supplemental notices."""
    primary, supplemental = [], []
    for parent, dirs, names in os.walk(directory):
        # A nested package is another crate, with its own notices.
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS and not (Path(parent) / d / "Cargo.toml").is_file())
        top = Path(parent) == directory
        for name in sorted(names):
            path = Path(parent) / name
            if top and is_text(name, PRIMARY):
                primary.append(path)
            elif is_text(name, PRIMARY) or is_text(name, SUPPLEMENTAL):
                supplemental.append(path)
    return primary, supplemental


def canonical_choice(expression: str) -> str | None:
    """The CANONICAL license a flat `A OR B` expression lets the crate be used under alone."""
    if "(" in expression or " AND " in expression or " WITH " in expression:
        return None
    choices = [c.strip() for c in re.split(r"\s+OR\s+|/", expression)]
    return next((c for c in choices if c in CANONICAL), None)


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


def verified(table: dict, crate: Crate, kind: str) -> Path | None:
    """The data directory `table` holds for the crate, after checking its version."""
    if crate.name not in table:
        return None
    directory, versions = table[crate.name]
    if crate.version not in versions:
        raise MissingText(
            f"{crate.name} {crate.version} is not one of the versions its {kind} text in "
            f"notices/{kind}/{directory}/ was checked against; check it and add the version in sh/notices.py"
        )
    return DATA / kind / directory


def texts(crates: list[Crate]) -> dict[str, set[str]]:
    """Each distinct notice text, with the crates that ship it."""
    ours = {words(read(ROOT / "LICENSE-MIT")), words(read(ROOT / "LICENSE-APACHE"))}
    found: dict[str, set[str]] = defaultdict(set)
    missing = []
    for crate in crates:
        primary, supplemental = license_files(crate.directory)
        if crate.license_file:
            primary.append(crate.directory / crate.license_file)
        try:
            if not primary and (vendored := verified(VENDORED, crate, "vendored")):
                primary = sorted(vendored.iterdir())
            if supplement := verified(SUPPLEMENTS, crate, "supplements"):
                supplemental += sorted(supplement.iterdir())
        except MissingText as error:
            missing.append(str(error))
            continue
        bodies = [read(path) for path in dict.fromkeys(primary)]
        if crate.local:
            bodies = [body for body in bodies if words(body) not in ours and not canonical_apache(body)]
        elif not bodies:
            license = canonical_choice(crate.license)
            if license is None:
                missing.append(
                    f"{crate.name} {crate.version} ({crate.license}) was published without license text; "
                    "add its upstream text under notices/vendored/ and to VENDORED in sh/notices.py"
                )
                continue
            bodies = [read(CANONICAL[license])]
        for body in bodies + [read(path) for path in dict.fromkeys(supplemental)]:
            found[read(CANONICAL["Apache-2.0"]) if canonical_apache(body) else body].add(crate.name)
    if missing:
        raise MissingText("\n".join(missing))
    return found


def render(artifact: str, found: dict[str, set[str]]) -> str:
    out = [
        f"Third-party notices for {ARTIFACTS.get(artifact, artifact)}.\n"
        "Generated by sh/notices.py from the crates it links; do not edit.\n\n"
        "Its own code is licensed under MIT or Apache-2.0 (https://github.com/moq-dev/moq);\n"
        "it includes the code below, each section naming the crates that ship that text.\n"
    ]
    for names, text in sorted((sorted(names), text) for text, names in found.items()):
        out.append(f"\n{RULE}\n{', '.join(names)}\n{RULE}\n\n{text}")
    return "".join(out)


def parse(text: str) -> dict[str, set[str]]:
    """The sections of rendered notices, as render() takes them."""
    parts = SECTION.split(text)
    found: dict[str, set[str]] = defaultdict(set)
    for names, body in zip(parts[1::2], parts[2::2], strict=True):
        found[body.rstrip("\n") + "\n"].update(names.split(", "))
    return found


def cargo_crates(root: Path, crate: str, targets: list[str], features: list[str]) -> list[Crate]:
    """The crates `crate` links for the targets and Cargo feature flags."""
    tree = run(
        "cargo",
        "tree",
        "--locked",
        f"--package={crate}",
        *[f"--target={target}" for target in targets],
        *features,
        # Build dependencies and proc macros run at build time and ship nothing.
        "--edges=normal,no-proc-macro",
        "--prefix=none",
        "--format={p}",
        cwd=root,
    )
    linked = {tuple(line.split()[:2]) for line in tree.splitlines()}
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version=1", "--all-features", cwd=root))
    workspace = set(metadata["workspace_members"])
    return [
        Crate(
            name=package["name"],
            version=package["version"],
            license=package["license"] or "",
            directory=Path(package["manifest_path"]).parent,
            local=package["id"] in workspace,
            license_file=package.get("license_file"),
        )
        for package in metadata["packages"]
        if (package["name"], f"v{package['version']}") in linked
    ]


def checkout(ref: str, into: Path) -> Path:
    """Extract the tree of `ref`, fetching it from origin when it is a tag this clone lacks."""
    if subprocess.run(["git", "-C", ROOT, "rev-parse", "--verify", "--quiet", ref], capture_output=True).returncode:
        tag = f"refs/tags/{ref}"
        run("git", "-C", ROOT, "fetch", "--quiet", "--depth=1", "--no-tags", "origin", f"{tag}:{tag}")
    archive = subprocess.run(["git", "-C", ROOT, "archive", ref], check=True, capture_output=True).stdout
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        tar.extractall(into, filter="data")
    return into


def package_dir(source: Path, name: str) -> tuple[Path, dict]:
    """The directory of package `name` in a source tree, as cargo finds it in a git checkout."""
    # Only Nix builds read sources this way; Ubuntu 22.04's Python 3.10 runs the rest.
    import tomllib

    for parent, dirs, names in os.walk(source):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        if "Cargo.toml" in names:
            manifest = tomllib.loads((Path(parent) / "Cargo.toml").read_text(encoding="utf-8"))
            if manifest.get("package", {}).get("name") == name:
                return Path(parent), manifest["package"]
    # A workspace crate's source holds only its license files.
    return source, {}


def dir_crates(manifest: Path, scratch: Path) -> list[Crate]:
    """The crates a JSON list names: each {name, version, src, local}, src a directory or .tar.gz."""
    crates = []
    for entry in json.loads(manifest.read_text(encoding="utf-8")):
        source = Path(entry["src"])
        if source.is_file():
            with tarfile.open(source) as tar:
                tar.extractall(scratch / source.name, filter="data")
            (source,) = (scratch / source.name).iterdir()
        source, package = package_dir(source, entry["name"])
        license = package.get("license", "")
        crates.append(
            Crate(
                name=entry["name"],
                version=entry["version"],
                license=license if isinstance(license, str) else "",
                directory=source,
                local=entry["local"],
                license_file=package.get("license-file") if isinstance(package.get("license-file"), str) else None,
            )
        )
    return crates


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    generate = commands.add_parser("generate", help="notices of a crate's cargo build")
    generate.add_argument("--crate", required=True)
    generate.add_argument("--target", action="append", required=True, help="a target the artifact ships; repeatable")
    generate.add_argument("--features", help="Cargo features the build enables")
    generate.add_argument("--no-default-features", action="store_true")
    generate.add_argument("--ref", help="read this release tag's tree instead of the checkout")
    generate.add_argument("--output", type=Path, required=True)
    dirs = commands.add_parser("dirs", help="notices of the crates a JSON list names")
    dirs.add_argument("--crate", required=True)
    dirs.add_argument("--manifest", type=Path, required=True)
    dirs.add_argument("--output", type=Path, required=True)
    merge = commands.add_parser("merge", help="the union of notices")
    merge.add_argument("--crate", required=True)
    merge.add_argument("--output", type=Path, required=True)
    merge.add_argument("inputs", type=Path, nargs="+")
    collect = commands.add_parser("collect", help="the union of the notices staged with prebuilt libraries")
    collect.add_argument("--crate", required=True)
    collect.add_argument("--features", help="Cargo features the libraries were built with")
    collect.add_argument("--ref", help="the release tag to generate from for a library staged without notices")
    collect.add_argument("--output", type=Path, required=True)
    collect.add_argument("slices", nargs="+", metavar="TARGET=DIR", help="a target and its library's directory")
    commands.add_parser("check", help="every artifact's every possible build has license text")
    args = parser.parse_args()

    try:
        if args.command == "generate":
            features = ([f"--features={args.features}"] if args.features else []) + (
                ["--no-default-features"] if args.no_default_features else []
            )
            with tempfile.TemporaryDirectory() as scratch:
                root = checkout(args.ref, Path(scratch)) if args.ref else ROOT
                found = texts(cargo_crates(root, args.crate, args.target, features))
            write(args.output, render(args.crate, found))
        elif args.command == "collect":
            features = [f"--features={args.features}"] if args.features else []
            found = defaultdict(set)
            with tempfile.TemporaryDirectory() as scratch:
                root = None
                for target, _, directory in (s.partition("=") for s in args.slices):
                    staged = Path(directory) / "THIRD-PARTY-NOTICES"
                    if staged.is_file():
                        part = parse(staged.read_text(encoding="utf-8"))
                    elif args.ref:
                        # TODO(migration): moq-ffi 0.22.4 and earlier staged no notices; drop this
                        # and --ref once packagers no longer restage them.
                        root = root or checkout(args.ref, Path(scratch))
                        part = texts(cargo_crates(root, args.crate, [target], features))
                    else:
                        raise MissingText(f"{staged} is missing, and no --ref names the release to generate it from")
                    for text, names in part.items():
                        found[text] |= names
            write(args.output, render(args.crate, found))
        elif args.command == "dirs":
            with tempfile.TemporaryDirectory() as scratch:
                found = texts(dir_crates(args.manifest, Path(scratch)))
            write(args.output, render(args.crate, found))
        elif args.command == "merge":
            found: dict[str, set[str]] = defaultdict(set)
            for path in args.inputs:
                for text, names in parse(path.read_text(encoding="utf-8")).items():
                    found[text] |= names
            write(args.output, render(args.crate, found))
        else:
            for crate in ARTIFACTS:
                texts(cargo_crates(ROOT, crate, ["all"], ["--all-features"]))
            stale = [(DATA / "vendored", {d for d, _ in VENDORED.values()})]
            stale.append((DATA / "supplements", {d for d, _ in SUPPLEMENTS.values()}))
            for directory, named in stale:
                for entry in sorted(directory.iterdir()):
                    if entry.is_dir() and entry.name not in named:
                        raise MissingText(f"sh/notices.py names no crate for {entry}")
    except MissingText as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
