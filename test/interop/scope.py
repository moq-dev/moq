"""Pick the interop clients a diff can break, for `test/interop/run.sh --changed BASE`.

Usage: scope.py < CHANGED_PATHS

Prints the `interop.sh` flags for the run, one per line, after a first line that is:

- `skip`: only documentation changed.
- `rust`: Rust-to-Rust alone, plus any clients `--with` names. Only crates no binding or relay
  builds on, or the clients themselves, changed, so the wire preflight has nothing to check.
- `active`: every active client, plus any frozen ones (Go, Kotlin, Swift) or GStreamer `--with`
  names because the diff touches them directly. Nightly's `--all` covers them otherwise.

The reason goes to stderr. A path nothing here recognizes selects `active`.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

DOCS = re.compile(r"^(README\.md|(doc|quest)/.*\.md)$")
# Consumed by every native binding, though their directories belong to one client.
SHARED = re.compile(r"^(cpp/moq/FFI_VERSION$|cpp/moq/cmake/moq-ffi\.cmake$|rs/libmoq/native-libs/)")
# What only one client builds from. libmoq is the C client's alone.
CLIENTS = {
    "python": re.compile(r"^(py|test/interop/clients/python)/"),
    "go": re.compile(r"^(go|sh/go|test/interop/clients/go)/"),
    "kt": re.compile(r"^(kt|sh/kt|test/interop/clients/kt)/"),
    "swift": re.compile(r"^(swift|test/interop/clients/swift)/"),
    "cpp": re.compile(r"^(cpp|test/interop/clients/cpp)/"),
    "js": re.compile(r"^(js/(watch|publish|browser/src/(ui|video))|test/interop/clients/js)/"),
    "c": re.compile(r"^(rs/libmoq|test/interop/clients/c)/"),
    "gst": re.compile(r"^rs/moq-gst/"),
}
# The clients `interop.sh --active` leaves out.
INACTIVE = {"go", "kt", "swift", "gst"}

# Crates whose whole normal and build dependency closure every binding or the relay runs.
ROOTS = ("moq-ffi", "libmoq", "moq-relay", "uniffi-bindgen")
# Crates that count themselves but not their dependencies: the CLI links every gateway, which only
# its own subcommands reach. The hack crate sets the features the others build with.
ALONE = ("moq-cli", "moq-interop", "workspace-hack")


def active_crates(crates, edges):
    """The names of the crates a change to which can break more than the Rust client."""
    missing = {*ROOTS, *ALONE} - crates.keys()
    if missing:
        raise SystemExit(f"scope.py: no such workspace crate: {', '.join(sorted(missing))}")
    closure, pending = set(), list(ROOTS)
    while pending:
        name = pending.pop()
        if name not in closure:
            closure.add(name)
            pending += [dep for crate, dep, kind in edges if crate == name and kind != "dev" and dep in crates]
    return closure | set(ALONE)


def select(paths, workspace):
    """The `(mode, clients, reason)` `paths` select.

    `workspace()` returns the crates as `{name: directory}`, each ending in `/`, and their
    `(crate, dependency, kind)` edges. It is called only when a path may be in a crate.
    """
    active = rust = None
    clients, active_dirs, owners = set(), None, {}
    for path in paths:
        if DOCS.search(path):
            continue
        client = next((name for name, pattern in CLIENTS.items() if pattern.search(path)), None)
        if client and not SHARED.search(path):
            clients.add(client)
            continue
        if path.startswith("rs/"):
            if active_dirs is None:
                crates, edges = workspace()
                active_dirs = {crates[name] for name in active_crates(crates, edges)}
                owners = sorted(crates.values(), key=len, reverse=True)
            owner = next((directory for directory in owners if path.startswith(directory)), None)
            if owner and owner not in active_dirs:
                rust = rust or path
                continue
        active = active or path

    if active:
        return "active", sorted(clients & INACTIVE), active
    if clients:
        return "rust", sorted(clients), "client changes only"
    if rust:
        return "rust", [], rust
    return "skip", [], "no client changes"


def cargo_workspace():
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
            check=True,
            stdout=subprocess.PIPE,
            text=True,
        ).stdout
    )
    root = Path(metadata["workspace_root"])
    packages = metadata["packages"]
    crates = {p["name"]: Path(p["manifest_path"]).parent.relative_to(root).as_posix() + "/" for p in packages}
    edges = [(p["name"], d["name"], d.get("kind") or "normal") for p in packages for d in p["dependencies"]]
    return crates, edges


def main():
    if len(sys.argv) != 1:
        raise SystemExit(__doc__)
    mode, clients, reason = select([line for line in sys.stdin.read().splitlines() if line], cargo_workspace)
    print(f"interop scope: {mode}{''.join(f' + {client}' for client in clients)} ({reason})", file=sys.stderr)
    print(mode)
    if mode == "active":
        print("--active")
    if clients:
        print("--with", ",".join(clients), sep="\n")


if __name__ == "__main__":
    main()
