"""Print the benchmarks each Nightly group times, found in the source tree.

usage: benches.py GROUP|--list

A Rust group prints one line per swole run: its label, then the Cargo arguments
selecting its bench targets. `js` prints one line per script: its label, then its
`PACKAGE/SCRIPT` name for `just js bench`. Fields are tab-separated, and --list
prints every group's lines with the group first.

Benchmarks are the workspace's Cargo bench targets and `js/*/bench/*.ts`, so
adding one takes no edit here: a target joins the label that claims its package,
or `extra`, unless sh/rs/instructions.sh counts it, and a script runs unless
another in its directory loads it. Labels and script names prefix the names of
the benchmark site's trends, so renaming one starts its trend over.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

# Each group's labels, and the packages whose bench targets each times in one build:
# `PACKAGE::TARGET` claims one target, and `PACKAGE` those no label claims by name.
# sh/gh/nightly.sh says why the groups split as they do.
RUST = {
    "rust-bench": {"net": ["moq-net"], "kio": ["kio"]},
    "rust-session": {"net-session": ["moq-net::session"]},
    "rust-track": {"net-track": ["moq-net::contended"]},
    "rust-shared": {"shared": ["moq-relay", "moq-stats", "moq-uring::worker_turns"]},
    "rust-relay": {"relay": ["moq-relay::session", "moq-relay::relay_endpoints", "moq-relay::relay_reconnect_burst"]},
    "rust-relay-burst": {"relay-burst": ["moq-relay::relay_reconnect_burst", "moq-relay::activity"]},
    "rust-relay-sim": {"relay-sim": ["moq-relay::relay_sim"]},
    "rust-gateways": {
        "hls": ["moq-hls::hls_export"],
        "srt": ["moq-srt"],
        "webrtc": ["moq-webrtc"],
        "rtmp": ["moq-rtmp"],
        "rtsp": ["moq-rtsp"],
    },
    # `extra` also takes every package no label names.
    "rust-extra": {"extra": [], "audio-capture": ["moq-audio::capture"]},
    "rust-standalone": {"qmux": ["qmux"], "msf": ["moq-msf"], "gst": ["moq-gst"], "auth": ["moq-auth"]},
    "rust-uring": {"uring": ["moq-uring"]},
}
# Labels that run each of their targets alone, as `LABEL-TARGET`.
ALONE = {"uring"}
# Features a package's benches build with beyond the ones their targets require. moq-net's
# groups share `_fuzz`, which exposes its codecs.
FEATURES = {"moq-net": ["_fuzz"]}
# Packages with a published release in the graph too, which `-p` cannot tell apart. swole
# finds a manifest in the base's worktree only by an absolute path.
AMBIGUOUS = {"moq-auth", "qmux"}

# Scripts no Nightly group runs: those run by hand, and the pages qmux.ts loads by a computed name.
LOCAL = {
    "js/net/bench/qmux-eager.ts",
    "js/net/bench/qmux-lazy.ts",
    "js/net/bench/qmux.ts",
    "js/net/bench/resume-history.ts",
    "js/net/bench/serve-browser.ts",
    "js/net/bench/write.ts",
    "js/publish/bench/audio.ts",
    "js/watch/bench/ring.ts",
}
# Trends named before the default, `PACKAGE-SCRIPT`, or a js/net script's own name.
LABELS = {
    "auth/jwt": "auth",
    "clock/timers": "clock",
    "hang/buffered": "buffered",
    "hang/cmaf": "cmaf",
    "hang/jitter": "jitter",
    "hang/slow-group": "slow-group",
    "room/room": "room",
    "signals/effect": "signals",
    "stats/stats": "stats",
    "watch/support": "audio-support",
    "watch/warmup": "audio-warmup",
}


def counted(root: Path) -> set[tuple[str, str]]:
    """The (package, target) benches sh/rs/instructions.sh counts, which no group times."""
    script = (root / "sh/rs/instructions.sh").read_text()
    targets = re.search(r"^targets=\(\n(.*?)^\)", script, re.M | re.S)
    if not targets:
        sys.exit("benches.py: sh/rs/instructions.sh has no targets=( list")
    return set(re.findall(r'"([\w-]+) ([\w-]+)"', targets[1]))


def rust() -> list[list[str]]:
    """Every Rust run as [group, label, argument...]."""
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
            cwd=ROOT,
            check=True,
            stdout=subprocess.PIPE,
        ).stdout
    )
    packages = {
        package["name"]: (package["manifest_path"], {t["name"]: t for t in package["targets"] if "bench" in t["kind"]})
        for package in metadata["packages"]
    }
    skipped = counted(ROOT)
    timed = {name: [t for t in targets if (name, t) not in skipped] for name, (_, targets) in packages.items()}
    benched = {name for name, targets in timed.items() if targets}
    claims = {claim for labels in RUST.values() for label in labels.values() for claim in label}
    for claim in sorted(claims):
        package, _, target = claim.partition("::")
        if package not in benched or (target and target not in timed[package]):
            sys.exit(f"benches.py: {claim} is not a timed bench target; update RUST")

    def expand(claim: str) -> list[tuple[str, str]]:
        package, _, target = claim.partition("::")
        if target:
            return [(package, target)]
        return [(package, name) for name in timed[package] if f"{package}::{name}" not in claims]

    runs = []
    for group, labels in RUST.items():
        for label, claimed in labels.items():
            if label == "extra":
                claimed = sorted(benched - claims)
            targets = [target for claim in claimed for target in expand(claim)]
            if label in ALONE:
                runs += [[group, f"{label}-{target[1]}", *arguments([target], packages)] for target in targets]
            elif targets:
                runs.append([group, label, *arguments(targets, packages)])
    return runs


def arguments(targets: list[tuple[str, str]], packages: dict) -> list[str]:
    """The Cargo arguments building exactly these (package, target) benches."""
    args, features = [], set()
    for package in dict.fromkeys(package for package, _ in targets):
        args += ["--manifest-path", packages[package][0]] if package in AMBIGUOUS else ["-p", package]
        features |= {f"{package}/{feature}" for feature in FEATURES.get(package, [])}
    names = dict.fromkeys(target for _, target in targets)
    # `--bench NAME` picks that name from every package selected.
    for package in {package for package, _ in targets}:
        for name in names.keys() & packages[package][1].keys():
            if (package, name) not in targets:
                sys.exit(f"benches.py: --bench {name} would also run {package}'s; claim it for another label in RUST")
    for package, target in targets:
        features |= {f"{package}/{feature}" for feature in packages[package][1][target].get("required-features", [])}
    if features:
        args += ["--features", ",".join(sorted(features))]
    return args + [word for name in names for word in ("--bench", name)]


def javascript() -> list[list[str]]:
    """Every script as ["js", label, PACKAGE/SCRIPT]."""
    texts = {path: path.read_text() for path in sorted(ROOT.glob("js/*/bench/*.ts")) if ".test." not in path.name}
    names = {path: f"{path.parts[-3]}/{path.stem}" for path in texts}
    local = {ROOT / script for script in LOCAL}
    if stale := {str(path) for path in local - names.keys()} | (LABELS.keys() - set(names.values())):
        sys.exit(f"benches.py: no such script, update LOCAL or LABELS: {' '.join(sorted(stale))}")
    runs = []
    for path, name in names.items():
        load = re.compile(rf"(?:\.|dir\}})/{re.escape(path.stem)}(?:\.ts)?[\"'`]")
        loaded = any(load.search(text) for other, text in texts.items() if other.parent == path.parent)
        if path in local or loaded:
            continue
        package, script = name.split("/")
        runs.append(["js", LABELS.get(name, script if package == "net" else f"{package}-{script}"), name])
    return runs


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    group = sys.argv[1]
    runs = (javascript() if group in ("js", "--list") else []) + (rust() if group != "js" else [])
    # Trends are named `rust/LABEL` or `js/LABEL`, whatever the group.
    labels = [f"{run[0].split('-')[0]}/{run[1]}" for run in runs]
    if repeated := {label for label in labels if labels.count(label) > 1}:
        sys.exit(f"benches.py: labels name more than one run: {' '.join(sorted(repeated))}")
    if group != "--list":
        runs = [run[1:] for run in runs if run[0] == group]
        if not runs:
            sys.exit(f"benches.py: no benchmarks in group {group!r}")
    print("\n".join("\t".join(run) for run in runs))


if __name__ == "__main__":
    main()
