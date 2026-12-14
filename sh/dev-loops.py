#!/usr/bin/env python3
"""Measure Nix shell startup and Hakari's Cargo workload from the repository root."""

import argparse
import concurrent.futures
import json
import os
import resource
import statistics
import subprocess
import tempfile
import time
import urllib.request
from pathlib import Path

NIX = ["nix", "--accept-flake-config"]


class _StatusProcessor(urllib.request.HTTPErrorProcessor):
    """Return every HTTP response so callers read a narinfo miss from its status."""

    def http_response(self, request, response):
        return response

    https_response = http_response


HTTP = urllib.request.build_opener(_StatusProcessor)
WORKLOADS = {
    "leaf": ["-p", "kio", "--tests"],
    "workspace": ["--workspace", "--all-targets", "--exclude", "*-fuzz"],
}


def run(args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs)


def timed(command, **kwargs):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter()
    subprocess.run(command, check=True, **kwargs)
    wall = time.perf_counter() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return wall, after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime


def flake(ref, shell):
    return f"{ref}#{shell}"


def download_size(path):
    key = path.removeprefix("/nix/store/").split("-", 1)[0]
    for cache in ("https://nix.moq.dev", "https://cache.nixos.org"):
        with HTTP.open(f"{cache}/{key}.narinfo", timeout=15) as result:
            if result.status in (403, 404):
                continue
            if result.status != 200:
                raise RuntimeError(f"{cache}/{key}.narinfo: HTTP {result.status}")
            fields = dict(line.split(": ", 1) for line in result.read().decode().splitlines())
        return int(fields["FileSize"])
    return None


def shells(base, names, downloads):
    system = run([*NIX, "eval", "--impure", "--raw", "--expr", "builtins.currentSystem"])
    refs = [("before", base, "default"), *((name, ".", name) for name in names)]
    results = {name: [] for name, _, _ in refs}
    # Realize each environment once. The timings use the same warm Nix store
    # and disable the evaluator's result cache for both commands.
    all_paths = {}
    with tempfile.TemporaryDirectory(dir=".tmp") as work:
        for name, ref, shell in refs:
            profile = str(Path(work, name).absolute())
            subprocess.run([*NIX, "develop", flake(ref, shell), "--profile", profile, "-c", "true"], check=True)
            all_paths[name] = json.loads(
                run([*NIX, "path-info", "--recursive", "--json", "--json-format", "1", os.path.realpath(profile)])
            )
        for trial in range(5):
            for name, ref, shell in refs[:: (-1) ** trial]:
                drv = flake(ref, f"devShells.{system}.{shell}.drvPath")
                evaluate = [*NIX, "eval", "--option", "eval-cache", "false", "--raw", drv]
                enter = [*NIX, "develop", "--option", "eval-cache", "false", flake(ref, shell), "-c", "true"]
                results[name].append(
                    (*timed(evaluate, stdout=subprocess.DEVNULL), *timed(enter, stdout=subprocess.DEVNULL))
                )
    sizes = {}
    if downloads:
        paths = sorted({path for closure in all_paths.values() for path in closure})
        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            sizes = dict(zip(paths, pool.map(download_size, paths), strict=True))
    print("shell paths nar_MiB cached_download_MiB missing timings_seconds(median[min,max])")
    for name, _, _ in refs:
        closure = all_paths[name]
        if downloads:
            compressed = [sizes[path] for path in closure]
            cached = f"{sum(size or 0 for size in compressed) / 2**20:.1f} {compressed.count(None)}"
        else:
            cached = "- -"
        timings = " ".join(f"{statistics.median(ts):.3f}[{min(ts):.3f},{max(ts):.3f}]" for ts in zip(*results[name]))
        print(
            f"{name} {len(closure)} {sum(info['narSize'] for info in closure.values()) / 2**20:.1f} {cached} {timings}"
        )
    print("Timing columns: eval wall, eval CPU, develop wall, develop CPU. Errors: 0.")


def hakari(label):
    for name, args in WORKLOADS.items():
        command = ["cargo", "check", "--locked", *args]
        graph = json.loads(
            run([*command, "-Z", "unstable-options", "--unit-graph"], env=os.environ | {"RUSTC_BOOTSTRAP": "1"})
        )
        log = Path(f".tmp/{label}-{name}.log")
        with log.open("w") as output:
            wall, cpu = timed(command, stdout=output, stderr=subprocess.STDOUT)
        cache = next((line.strip() for line in log.read_text().splitlines() if line.startswith("mbx[cache]:")), "")
        print(f"{label} {name}: {len(graph['units'])} units, {wall:.2f}s wall, {cpu:.2f}s CPU, {cache}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="mode", required=True)
    shell = sub.add_parser("shells")
    shell.add_argument("base", help="Baseline flake reference without an attribute")
    shell.add_argument("names", nargs="+")
    shell.add_argument("--downloads", action="store_true", help="Fetch compressed sizes from public cache metadata")
    cargo = sub.add_parser("hakari")
    cargo.add_argument("label")
    args = parser.parse_args()
    Path(".tmp").mkdir(exist_ok=True)
    if args.mode == "shells":
        shells(args.base, args.names, args.downloads)
    else:
        hakari(args.label)


if __name__ == "__main__":
    main()
