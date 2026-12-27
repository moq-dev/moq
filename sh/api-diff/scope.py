"""Print the published surfaces a diff can change, for `sh/api-diff/run.sh --changed=BASE`.

Usage: python3 sh/api-diff/scope.py BASE

Prints `rust <crate>`, `js <package>`, `ffi`, and `floors` lines, or nothing when the diff
reaches no published surface:

- Rust: each published library crate owning a changed file, plus every published
  crate whose library builds on one (normal and build dependencies; a
  dev-dependency reaches only tests). A crate's `benches/`, `tests/`,
  `examples/`, and Markdown are no API. A root Cargo.toml or Cargo.lock change
  seeds the crates sh/rs/lock-seeds.py says it reaches.
- JS: each published `@moq/*` package (at either end) whose committed
  `api/*.api.md` reports or manifest changed. `just check`, which the queue runs
  first, holds every changed package's and dependent's reports to its code, so a
  package whose reports did not move has an unchanged API.
- FFI: a change to libmoq's or moq-ffi's source, build script, or manifest, or a
  dependency bump reaching either. moq.h comes from libmoq's own source (cbindgen
  with `with_src`), and only moq-ffi exports UniFFI items, so a change elsewhere
  cannot move either header; scope.test.py holds both facts.
- Floors: a change to any manifest that can declare a published package's minimum
  runtime (sh/api-diff/floors.py), which is cheap enough to check whole.

The tool itself, the toolchain, Cargo's config, and a flake.lock move of an input
that supplies tools select every surface.
"""

import functools
import json
import re
import subprocess
import sys
from pathlib import Path

import floors

ROOT = Path(__file__).resolve().parents[2]

# Inputs every surface's result depends on: the diff itself and the scripts that select it,
# the Rust toolchain and Cargo's config (rustdoc JSON, the `build-ffi` alias), and the dev
# shell's tools (cargo-semver-checks, uniffi-bindgen-cpp), which flake.nix pins and builds.
EVERYTHING = re.compile(
    r"^(sh/api-diff/|sh/quest\.sh$|sh/rs/lock-seeds\.py$|sh/flake-inputs\.py$|flake\.nix$|rust-toolchain\.toml$|\.cargo/)"
)
# flake.lock inputs that supply no tool the diff runs (sh/flake-inputs.py names them).
TOOLLESS_INPUTS = {"quest", "swole"}
# No library API: a crate's own targets and docs.
NOT_API = re.compile(r"^(benches|tests|examples)/|\.md$")
# Feature unification only; every crate depends on it, so seeding it would select all.
HACK = "workspace-hack"
FFI_CRATES = {"libmoq", "moq-ffi"}
# What uniffi-bindgen-cpp renders moq-ffi's surface with (sh/api-diff/ffi.sh).
FFI_CONFIG = "cpp/moq/uniffi.toml"
# What either header is generated from, within its crate; packaging and C fixtures are not.
FFI_INPUT = re.compile(r"^(src/|(build|header)\.rs$|Cargo\.toml$)")
# js/common renders every report, so it can move any baseline.
JS_RENDERER = re.compile(r"^js/common/(api|bundled|deps)\.ts$")
JS_SURFACE = re.compile(r"^js/([^/]+)/(api/.*\.api\.md|package\.json)$")


def select(paths, crates, edges, js_packages, lock_seeds, flake_moved):
    """The surfaces `paths` reach, as `{"rust": set, "js": set, "ffi": bool, "floors": bool}`.

    `crates` lists each workspace crate as `{name, dir, published, lib}` with `dir`
    ending in `/`; `edges` holds `(crate, dependency, kind)` triples; `js_packages`
    maps each `js/` directory to `{name: published}`, holding the name it has at either
    end (two when renamed in place) and whether that name is published there.
    `lock_seeds()` returns the crates a root manifest or lockfile change reaches, or
    `"ALL"`; `flake_moved()` returns the moved flake inputs, or `{"full"}`.
    """
    published = {c["name"] for c in crates if c["published"] and c["lib"]}
    js_published = {name for names in js_packages.values() for name, live in names.items() if live}
    everything = {"rust": published, "js": js_published, "ffi": True, "floors": True}

    seeds, locked, js, ffi = set(), set(), set(), False
    by_depth = sorted(crates, key=lambda c: -len(c["dir"]))
    for path in paths:
        if EVERYTHING.search(path):
            return everything
        if path == "flake.lock":
            if not flake_moved() <= TOOLLESS_INPUTS:
                return everything
            continue
        if path in ("Cargo.toml", "Cargo.lock"):
            found = lock_seeds()
            if found == "ALL":
                return everything
            locked |= set(found)
            continue
        if path == FFI_CONFIG:
            ffi = True
            continue
        if JS_RENDERER.search(path):
            js |= js_published
            continue
        if match := JS_SURFACE.search(path):
            js |= {name for name, live in js_packages.get(match[1], {}).items() if live}
            continue
        owner = next((c for c in by_depth if path.startswith(c["dir"])), None)
        if owner is None or NOT_API.search(path[len(owner["dir"]) :]):
            continue
        if owner["name"] in FFI_CRATES and FFI_INPUT.search(path[len(owner["dir"]) :]):
            ffi = True
        seeds.add(owner["name"])

    # A dependency bump reaching either FFI crate can move what its generator emits.
    ffi = ffi or bool(locked & FFI_CRATES)
    seeds = (seeds | locked) - {HACK}
    # A library rebuilds on a normal or build dependency, so walk those backwards.
    reached = set(seeds)
    while True:
        grown = reached | {crate for crate, dep, kind in edges if kind != "dev" and dep in reached}
        if grown == reached:
            break
        reached = grown
    return {"rust": reached & published, "js": js, "ffi": ffi, "floors": any(map(floors.MANIFEST.match, paths))}


def run(*args):
    return subprocess.run(args, cwd=ROOT, check=True, capture_output=True, text=True).stdout


def workspace():
    """The workspace crates and their dependency edges, from `cargo metadata`."""
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"))
    root = metadata["workspace_root"].rstrip("/") + "/"
    crates = [
        {
            "name": p["name"],
            "dir": str(Path(p["manifest_path"]).parent.relative_to(root)) + "/",
            "published": p.get("publish") != [],
            "lib": any(kind in ("lib", "rlib") for t in p["targets"] for kind in t["kind"]),
        }
        for p in metadata["packages"]
    ]
    edges = [
        (p["name"], d["name"], d.get("kind") or "normal")
        for p in metadata["packages"]
        for d in p["dependencies"]
        if d.get("target") != "cfg(any())"
    ]
    return crates, edges


def js_workspace(base):
    """Each `js/` directory's package names at either end, and whether each is published at either."""
    found = {}
    listed = run("git", "ls-tree", "-r", "--name-only", base, "--", "js")

    def note(directory, manifest):
        live = bool(manifest.get("scripts", {}).get("release")) and not manifest.get("private")
        names = found.setdefault(directory, {})
        names[manifest["name"]] = names.get(manifest["name"], False) or live

    for path in sorted(ROOT.glob("js/*/package.json")):
        note(path.parent.name, json.loads(path.read_text()))
    for path in listed.splitlines():
        if match := re.fullmatch(r"js/([^/]+)/package\.json", path):
            note(match[1], json.loads(run("git", "show", f"{base}:{path}")))
    return found


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    base = run("bash", "sh/quest.sh", "changed", "--merge-base", sys.argv[1]).strip()
    paths = [line for line in run("bash", "sh/quest.sh", "changed", base).splitlines() if line]
    crates, edges = workspace()

    @functools.cache
    def lock_seeds():
        seeds = run("python3", "sh/rs/lock-seeds.py", base).split()
        return "ALL" if seeds == ["ALL"] else seeds

    def flake_moved():
        return set(run("python3", "sh/flake-inputs.py", base).split())

    picked = select(paths, crates, edges, js_workspace(base), lock_seeds, flake_moved)
    for name in sorted(picked["rust"]):
        print(f"rust {name}")
    for name in sorted(picked["js"]):
        print(f"js {name}")
    if picked["ffi"]:
        print("ffi")
    if picked["floors"]:
        print("floors")


if __name__ == "__main__":
    main()
