#!/usr/bin/env python3
"""Run checks, builds and tests for changed Bun workspaces and their dependents."""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEPENDENCIES = ("dependencies", "devDependencies", "peerDependencies", "optionalDependencies")
SOURCES = (".ts", ".tsx", ".mts", ".cts", ".js", ".mjs", ".cjs")
# Tooling every package runs from its scripts by path, which no manifest edge records, so a change
# to it checks every package.
SHARED = ("js/common",)
# Packages whose dist/ sh/js/install.py already materializes via root postinstall under
# .tmp/bun-install.lock (and invalidates via its fingerprint of js/libav and Nix inputs).
# Rebuilding them outside that lock would delete dist/ while parallel lanes run install.py.
INSTALL_BUILT = frozenset({"@moq/libav"})
# A string literal climbing out of its directory, like a test reading a shared corpus.
RELATIVE = re.compile(r"""["'`]((?:\.\./)+[^"'`$?\s]*)""")
# A `tsc` invocation that emits from a project, however the build script spells it.
TSC = re.compile(r"(?:^|[\s;&|])tsc\s+-[bp]\s")


def inputs(root, directory):
    """Paths outside a workspace that its sources name relative to themselves.

    These include path-algebra test strings that name nothing, which can only
    over-select, and inputs a diff deletes, whose readers must still run.
    """
    found = set()
    for folder, children, files in os.walk(root / directory):
        children[:] = [child for child in children if child not in ("node_modules", "dist")]
        for file in files:
            if not file.endswith(SOURCES):
                continue
            for literal in RELATIVE.findall((Path(folder) / file).read_text(errors="replace")):
                path = os.path.relpath(os.path.normpath(os.path.join(folder, literal)), root)
                # Skip paths in this workspace or its ancestors, outside the repository, and
                # installed packages (the lockfile covers them).
                if (
                    path in (".", "..")
                    or path.startswith("../")
                    or "node_modules" in path.split("/")
                    or path == directory
                    or path.startswith(directory + "/")
                    or directory.startswith(path + "/")
                ):
                    continue
                found.add(path)
    return found


def reads(path, target):
    """Whether a changed path is an input, lies under it, or is an extensionless import's file."""
    return path == target or path.startswith(target + "/") or os.path.splitext(path)[0] == target


def selection(root, paths, units=None):
    """Read ownership and dependency edges from the current workspace manifests.

    UNITS names the packages to run outright, as `quest test` passes the ones its
    cache missed after selecting dependents itself (quest.toml).
    """
    manifest = json.loads((root / "package.json").read_text())
    packages = {}
    for directory in manifest["workspaces"]:
        # This workspace uses literal directories, like common/deps.ts. Refuse a
        # new manifest shape rather than silently checking an incomplete graph.
        if re.search(r"[*?\[\]{}!]", directory):
            raise ValueError(f"unsupported workspace pattern: {directory}")
        package = json.loads((root / directory / "package.json").read_text())
        name = package["name"]
        if name in packages:
            raise ValueError(f"duplicate workspace name: {name}")
        packages[name] = {"directory": directory, "manifest": package, "inputs": inputs(root, directory)}

    selected = set()
    # A workspace's `bench/` is no export, so no dependent can import it: only its owner checks it.
    benched = set()
    fallback = paths is None
    for path in paths or []:
        owners = [
            (name, p["directory"])
            for name, p in packages.items()
            if path == p["directory"] or path.startswith(p["directory"] + "/")
        ]
        if not owners or any(path == shared or path.startswith(shared + "/") for shared in SHARED):
            fallback = True
            break
        name, directory = max(owners, key=lambda owner: len(owner[1]))
        (benched if path.startswith(directory + "/bench/") else selected).add(name)
        # Manifests miss a package reading another tree's files, so add those readers too.
        selected |= {name for name, package in packages.items() if any(reads(path, i) for i in package["inputs"])}

    if units is not None:
        if unknown := sorted(set(units) - set(packages)):
            raise ValueError(f"unknown workspace packages: {' '.join(unknown)}")
        selected = set(units)
        fallback = selected == set(packages)
    elif fallback:
        selected = set(packages)
    else:
        while True:
            dependents = {
                name
                for name, package in packages.items()
                if any(dep in selected for field in DEPENDENCIES for dep in package["manifest"].get(field, {}))
            }
            expanded = selected | dependents
            if expanded == selected:
                break
            selected = expanded
        selected |= benched

    return {
        "packages": {name: packages[name] for name in sorted(selected)},
        "workspaces": [p["directory"] for p in packages.values()],
        "manifests": {name: p["manifest"] for name, p in packages.items()},
        "inputs": sorted(set().union(*(p["inputs"] for p in packages.values()))),
        "all": fallback,
    }


def node_loaded(manifest):
    """Whether a published package emits its JS with `tsc` rather than vite, so Node must load it as published."""
    build = manifest.get("scripts", {}).get("build", "")
    return not manifest.get("private") and bool(TSC.search(build)) and "vite build" not in build


def runtime_closure(manifests, names):
    """The workspace packages a consumer of these installs alongside them."""
    found = set()
    pending = list(names)
    while pending:
        manifest = manifests[pending.pop()]
        for field in ("dependencies", "peerDependencies"):
            for dep in manifest.get(field, {}):
                if dep in manifests and dep not in found:
                    found.add(dep)
                    pending.append(dep)
    return found


def unmapped(root, paths):
    """Existing inputs the dispatcher's static JS impact map misses, so changing one would skip its readers."""
    impact = re.compile(re.search(r"^module js '([^']*)'", (root / "sh/dispatch.sh").read_text(), re.M).group(1))
    # A directory input matches through the files under it, and an import through its file.
    return [
        path
        for path in paths
        if any((root / c).exists() for c in (path, *(path + e for e in SOURCES)))
        and not any(impact.search(c) for c in (path, path + "/", *(path + e for e in SOURCES)))
    ]


def run(action, plan):
    packages = plan["packages"]
    if not packages:
        print("js: no packages affected; skipping.")
        return
    print("js: selecting " + " ".join(packages), flush=True)
    os.chdir(ROOT)

    def command(*args, cwd=ROOT):
        subprocess.run(args, cwd=cwd, check=True)

    def scripts(verb):
        filters = [
            f"--filter={name}"
            for name, package in packages.items()
            if verb in package["manifest"].get("scripts", {}) and not (verb == "build" and name in INSTALL_BUILT)
        ]
        if filters:
            if os.environ.get("GITHUB_ACTIONS") == "true":
                concurrency = ["--parallel"] if verb in ("check", "test") else []
            else:
                concurrency = ["--sequential"]
            command("bun", "run", *concurrency, *filters, "--elide-lines=0", verb)

    def reports():
        # Each published package's API reports against its fresh build; `just fix` sets
        # MOQ_API_REPORT=update to rewrite them. No package build runs this, so a consumer
        # building one from source needs none of the report toolchain.
        directories = [
            package["directory"] for package in packages.values() if "release" in package["manifest"].get("scripts", {})
        ]
        if directories:
            command("bun", "js/common/api.ts", "check", *directories)

    def parallel(*tasks):
        if len(tasks) <= 1:
            for task in tasks:
                task()
            return
        with ThreadPoolExecutor(max_workers=len(tasks)) as pool:
            futures = [pool.submit(task) for task in tasks]
            for future in futures:
                future.result()

    command("uv", "run", "--no-project", "python", str(ROOT / "sh/js/install.py"), "frozen")
    if action == "test":
        # The root run skips `.env`, which Bun would load from here, so a developer's file
        # can't change a result; the packages run from their own directories, which have none.
        parallel(
            lambda: command("python3", "sh/js/playwright.test.py"),
            lambda: command(
                "bun",
                "--no-env-file",
                "test",
                "js/common/api.test.ts",
                "js/common/constructors.test.ts",
                "js/common/deps.test.ts",
                "js/common/worklet.test.ts",
                "js/common/propagation.test.ts",
                "js/common/release.test.ts",
            ),
            lambda: scripts("test"),
        )
        return
    if action == "build":
        scripts("build")
        reports()
        return

    missing = unmapped(ROOT, plan["inputs"])
    if missing:
        raise RuntimeError("add these cross-tree JS inputs to the js pattern in sh/dispatch.sh: " + " ".join(missing))

    def check_import_meta_env():
        result = subprocess.run(
            [
                "grep",
                "-rn",
                "--include=*.ts",
                "--include=*.tsx",
                "--exclude-dir=node_modules",
                "--exclude-dir=dist",
                r"import\.meta\.env",
                "js",
            ]
        )
        if result.returncode != 1:
            raise RuntimeError("import.meta.env scan found a reference or failed")

    def check_harnesses():
        if plan["all"]:
            command("bun", "check", "--no-script", "-p", "test/tsconfig.json")
        else:
            # Unowned harnesses have no manifest dependency edges, so keep checking
            # them. Exclude only workspace harnesses outside this selection.
            selected_dirs = {p["directory"] for p in packages.values()}
            excluded = [
                str(ROOT / directory)
                for directory in plan["workspaces"]
                if directory.startswith("test/") and directory not in selected_dirs
            ]
            harness = json.loads((ROOT / "test/tsconfig.json").read_text())
            descriptor, name = tempfile.mkstemp(suffix=".local.json", dir=ROOT / "test")
            try:
                with os.fdopen(descriptor, "w") as config:
                    json.dump({"extends": "./tsconfig.json", "exclude": harness.get("exclude", []) + excluded}, config)
                command("bun", "check", "--no-script", "-p", name)
            finally:
                Path(name).unlink()

    # Read-only static checks and package typechecks share no mutable outputs.
    # On CI, overlap package builds with them as well since workspace exports point to src/.
    readonly = [
        lambda: command("python3", "sh/rs/stats-docs.py"),
        check_import_meta_env,
        lambda: command("python3", "sh/js/playwright.py"),
        lambda: command("bun", "js/common/deps.ts"),
        lambda: scripts("check"),
        check_harnesses,
    ]
    if os.environ.get("GITHUB_ACTIONS") == "true":
        parallel(*readonly, lambda: scripts("build"))
    else:
        parallel(*readonly)
        scripts("build")

    def check_dist():
        # Node rejects an extensionless relative import that Bun and bundlers accept, and plain `tsc`
        # rewrites only those ending in `.ts`, so load every published `tsc` build under Node.
        loaded = [name for name, package in packages.items() if node_loaded(package["manifest"])]
        if loaded:
            # The check loads each workspace dependency from its dist, so build the unselected ones.
            if missing := sorted(runtime_closure(plan["manifests"], loaded) - set(packages) - INSTALL_BUILT):
                command("bun", "run", *(f"--filter={name}" for name in missing), "--elide-lines=0", "build")
            command("node", "sh/js/dist-imports.test.mjs", *(packages[name]["directory"] for name in loaded))
        if "@moq/clock" in packages:
            command("bun", "sh/js/clock-copies.mjs")
        for name in ("@moq/watch", "@moq/publish"):
            if name in packages:
                path = "./" + packages[name]["directory"] + "/dist/index.js"
                command("bun", "-e", f"await import({json.dumps(path)})")

    parallel(reports, check_dist)


def main():
    """usage: workspace.py check|test|build|plan CHANGED|--all|--units NAME..."""
    action, source, *names = sys.argv[1:]
    if action not in ("check", "test", "build", "plan"):
        raise ValueError(f"unsupported action: {action}")
    if names and source != "--units":
        raise ValueError(main.__doc__)
    if source == "--units":
        plan = selection(ROOT, None, units=names)
    else:
        plan = selection(ROOT, None if source == "--all" else Path(source).read_text().splitlines())
    if action == "plan":
        print(json.dumps(plan, default=sorted))
    else:
        if (
            plan["packages"]
            and os.environ.get("GITHUB_ACTIONS") != "true"
            and os.environ.get("LOCAL_SUPERVISED") != "1"
        ):
            os.execvp(
                "bash",
                ["bash", str(ROOT / "sh/local.sh"), sys.executable, str(Path(__file__).resolve()), *sys.argv[1:]],
            )
        started = time.monotonic()
        run(action, plan)
        print(f"js: {action} finished in {time.monotonic() - started:.2f}s", flush=True)


if __name__ == "__main__":
    main()
