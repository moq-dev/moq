#!/usr/bin/env python3
"""Build the packaged tarball of every workspace crate version that crates.io lacks.

These are the versions `release-plz release` would publish. One `cargo package` covers them all,
since only then does Cargo resolve a crate's requirement on a sibling that is unpublished too.
Published versions are left out, so a crate that needs a sibling's unreleased change without
bumping that sibling fails here as it would on publish.
"""

import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path


def index_path(name):
    """Where the sparse index keeps a crate: 3/k/kio, ha/ng/hang."""
    name = name.lower()
    match len(name):
        case 1 | 2:
            return f"{len(name)}/{name}"
        case 3:
            return f"3/{name[0]}/{name}"
        case _:
            return f"{name[:2]}/{name[2:4]}/{name}"


def published(names, index):
    """Every version of each crate that the registry has, yanked ones included."""
    with tempfile.TemporaryDirectory() as directory:
        files = {name: Path(directory, name) for name in names}
        fetches = [arg for name in names for arg in ("-o", str(files[name]), f"{index}/{index_path(name)}")]
        # Retries a timeout, a refused connection, or a 408, 429, or 5xx; anything else still fails.
        command = ["curl", "-sS", "--parallel", "--retry", "4", "--retry-connrefused"]
        command += ["-w", "%{http_code} %{filename_effective}\n", *fetches]
        lines = subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE).stdout.splitlines()
        statuses = {Path(path).name: status for status, path in (line.split(" ", 1) for line in lines)}
        versions = {}
        for name, file in files.items():
            match statuses.get(name):
                case "200":
                    versions[name] = {json.loads(line)["vers"] for line in file.read_text().splitlines()}
                case "404":
                    versions[name] = set()
                case status:
                    raise ValueError(f"crates.io index returned {status} for {name}")
        return versions


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--index", default="https://index.crates.io", help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        command = ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
        metadata = json.loads(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)
        # `publish` lists the registries a crate may go to: null is any of them, empty is none.
        crates = {p["name"]: p["version"] for p in metadata["packages"] if p["publish"] != []}
        if not crates:
            raise ValueError("the workspace has no publishable crate")
        versions = published(crates, args.index)
        # The version tells a crate from the published release of it that a dependency may lock.
        specs = [f"{name}@{version}" for name, version in crates.items() if version not in versions[name]]
        if not specs:
            print("verify packages: crates.io has every workspace crate's version")
            return 0
        print(f"verify packages: {' '.join(specs)}", flush=True)
        flags = [arg for spec in specs for arg in ("-p", spec)]
        subprocess.run(["cargo", "package", "--locked", *flags], check=True)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(f"verify packages: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
