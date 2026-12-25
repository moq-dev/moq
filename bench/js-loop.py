#!/usr/bin/env python3
"""Time the local JS edit loop: `sh/js/workspace.py check` and `test` after a `@moq/net` edit.

Each sample edits js/net/src/track.ts, runs the action on that one-file change list, and restores
the file. Scenarios:

- internal: a trailing comment, so the emitted `.d.ts` files stay the same.
- dts: a new export from the internal track.ts, so its `.d.ts` changes but no API report does.
- public: a fresh TSDoc comment on the public Item type, changing the rendered reference.
- cold: the internal edit after deleting every package's dist/ (but the install's), TypeScript build
  info, and the local package, API report and doc site caches. The doc site's machine-wide TypeDoc reference
  cache stays, as a fresh checkout shares it.

Wall time is the action's; CPU is the user and system time of every process it waited for.
Run it admitted once, as `quest gate python3 bench/js-loop.py`, so the actions inside run at once.
"""

import argparse
import json
import resource
import shutil
import signal
import subprocess
import sys
import time
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TRACK = ROOT / "js/net/src/track.ts"


def edit(scenario, original):
    nonce = uuid.uuid4().hex[:8]
    if scenario == "public":
        marker = "What {@link Ordered.nextItem} returns next."
        if original.count(marker) != 1:
            raise ValueError("public benchmark needs the Item TSDoc in track.ts")
        return original.replace(marker, f"{marker} Benchmark probe {nonce}.")
    if scenario == "dts":
        return original + f"\n/** Benchmark probe. */\nexport const benchProbe{nonce} = 0;\n"
    return original + f"\n// bench {nonce}\n"


def cold():
    # @moq/libav's dist is the install's own output (sh/js/install.py), so it stays.
    for package in (ROOT / "js").iterdir():
        if package.name != "libav":
            shutil.rmtree(package / "dist", ignore_errors=True)
    for info in ROOT.glob("js/*/**/*.tsbuildinfo"):
        if "node_modules" not in info.parts:
            info.unlink()
    for cache in ("moq-api", "moq-package", "moq-models", "moq-sphinx"):
        shutil.rmtree(ROOT / "node_modules/.cache" / cache, ignore_errors=True)
    for stamp in ("moq-doc-site-mpa", "moq-doc-site-full"):
        (ROOT / "node_modules/.cache" / stamp).unlink(missing_ok=True)


def sample(action, scenario, changed):
    original = TRACK.read_text()
    try:
        if scenario == "cold":
            cold()
        TRACK.write_text(edit(scenario, original))
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
        started = time.monotonic()
        result = subprocess.run(
            ["python3", "sh/js/workspace.py", action, str(changed)],
            cwd=ROOT,
            # Package scripts print to stdout, so keep it with stderr for a failure's report.
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        wall = time.monotonic() - started
        after = resource.getrusage(resource.RUSAGE_CHILDREN)
    finally:
        TRACK.write_text(original)
    if result.returncode != 0:
        sys.exit(f"{action} {scenario} failed:\n{result.stdout}")
    cpu = after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime
    return {"action": action, "scenario": scenario, "wall": round(wall, 2), "cpu": round(cpu, 2)}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--actions", nargs="+", default=["check", "test"], choices=["check", "test"])
    parser.add_argument(
        "--scenarios",
        nargs="+",
        default=["internal", "dts", "public", "cold"],
        choices=["internal", "dts", "public", "cold"],
    )
    parser.add_argument("--samples", type=int, default=3)
    args = parser.parse_args()

    # Exit through each sample's `finally` on SIGTERM, as from `quest gate`, so track.ts is restored.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(128 + signal.SIGTERM))
    # Every scenario, cold too, measures with the install already in place.
    # Its logs go to stderr, so stdout carries only the samples' JSON lines.
    subprocess.run(
        ["uv", "run", "--no-project", "python", "sh/js/install.py", "frozen"], cwd=ROOT, stdout=sys.stderr, check=True
    )
    changed = ROOT / ".tmp/js-loop.list"
    changed.parent.mkdir(exist_ok=True)
    changed.write_text("js/net/src/track.ts\n")
    for scenario in args.scenarios:
        for action in args.actions:
            if scenario != "cold":
                # Warm the builds and caches for this scenario, as the one before it may
                # have left the doc site's stamp keyed on another edit.
                sample(action, scenario, changed)
            for _ in range(args.samples if scenario != "cold" else 1):
                print(json.dumps(sample(action, scenario, changed)), flush=True)


if __name__ == "__main__":
    main()
