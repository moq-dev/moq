#!/usr/bin/env python3
"""Measure a kuic change against a base commit (see rs/kuic/AGENTS.md and bench/kuic/README.md).

    bench/kuic.py count   [--base REV]   # per-PR instruction counts of every counted row, and their bounds
    bench/kuic.py compare [--base REV] [--hardware] [--copies N] [--repetitions N] [--cpu N]

The head is this checkout's working tree; the base defaults to its merge-base with origin/main.
`count` is what PRs run under `rs/kuic/AGENTS.md`. `compare` adds the benches' code size and,
when a count or `.text` moved (or unconditionally with `--hardware`, as planned nightly and
pre-release runs do), the hardware pass: cycles and instruction-cache refills per instruction
under `perf stat`, each against the A/A spread over copies of both sides' binaries, time per call
from `swole bench`'s paired change, flagged past 2%, and the paired QUIC relay rounds
against their A/A. It prints the Markdown table and exits 1 on a miss, or 2 on a number it
refuses to stand behind.
"""

import argparse
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACKAGE = "kuic"
TARGETS = ("endpoint", "receive", "sent_packets", "streams")

# A counted row has no instruction bound against its base, rows that negotiate an opt-in
# extension (multipath's `*_negotiated*`) included: the PR explains each row that rose and
# reports how much it changed (rs/kuic/AGENTS.md).
# Hardware pass bounds below come from bench/kuic/README.md.
# A `*_negotiated` row counts a connection that negotiated multipath at a path limit of one, a
# `*_negotiated4` row at four, and a `*_negotiated4_backup` row at four with a second path open as
# an idle backup. Each is also shown against the one-path row of its workload at the head, the row
# named without the suffix, for information only.
NEGOTIATED_SUFFIX = re.compile(r"_negotiated4?(?:_backup)?(?=\[|$)")

# Rows of benches that run no connection code, by `<file>::<path>` prefix, and the sources each
# measures: they move only when the change touched those sources, or what builds them, and are
# then reported like any other row.
CONTROLS = {
    "streams.rs::schedule::": (
        "rs/kuic/src/connection/streams/schedule.rs",
        "rs/kuic/benches/streams.rs",
    ),
    "sent_packets.rs::": (
        "rs/kuic/src/connection/sent_packets.rs",
        # Each sent packet stores its stream metadata inline.
        "rs/kuic/src/frame.rs",
        "rs/kuic/src/connection/slots.rs",
        "rs/kuic/src/connection/spaces.rs",
        "rs/kuic/benches/sent_packets.rs",
    ),
}
# What builds every bench: dependencies, the release profile (LTO, codegen units), the toolchain, and the count.
BUILD_INPUTS = (
    "Cargo.lock",
    "Cargo.toml",
    "rust-toolchain.toml",
    "flake.lock",
    ".cargo/config.toml",
    "flake.nix",
    "rs/kuic/Cargo.toml",
    "sh/rs/instructions.sh",
)
BUILD_DIRS = (
    "rs/kio/",
    "rs/kongest/",
    "rs/moq-crypto/",
    "rs/workspace-hack/",
)

# Where a binary's pages land moved cycles per instruction by up to 9%, and refills by up to 12%,
# between byte-identical copies on the measurement host; a wider A/A means the host was not quiet.
AA_LIMIT = 0.15
# Repetitions of one binary agreed within 0.6% on a quiet host; wider means something disturbed them.
REPEAT_LIMIT = 0.03

# The targets the hardware pass counts under `perf stat`. swole's harness runs no single row outside
# swole (kixel-ai/swole#276), so a run with no arguments calls each of the target's rows once after
# its setup: a count holds every row and setup, and compares only as a ratio between copies.
COUNTER_TARGETS = ("receive", "streams", "endpoint")
# The rows `swole bench` times paired (bench/kuic/README.md), by swole name.
TIMING_ROWS = tuple(
    f"rs/kuic/benches/{name}"
    for name in (
        "receive.rs::receive_lease[read/streams_256/packets_16]",
        "streams.rs::send_write_counted[streams_1/bytes_16384]",
        "streams.rs::send_write_size[streams_1/bytes_64]",
        "endpoint.rs::endpoint_handshake::plaintext",
        "streams.rs::connection_blocked[live_64/churn_256]",
    )
)
# User space only, no more than the five counters the measurement host has free. AMD's refill
# events, since the generic L1-icache-load-misses differed by up to 13% between identical copies.
EVENTS = ("instructions:u", "cycles:u", "branch-misses:u", "ic_cache_fill_l2:u", "ic_cache_fill_sys:u")
# Reported beside the judged figures, never judged: they move between copies too much to.
REPORTED = ("stalled-cycles-frontend:u", "iTLB-load-misses:u")


class Refused(Exception):
    """A number the run cannot stand behind; it names the cause and prints no table."""


def log(message):
    print(f"kuic.py: {message}", file=sys.stderr, flush=True)


def run(command, **kwargs):
    log("$ " + " ".join(map(str, command)))
    return subprocess.run(command, check=True, **kwargs)


def git(*args, cwd=None):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


def change(base, head):
    return head / base - 1


def pct(value):
    return f"{value * 100:+.2f}%"


# ---- Inputs -----------------------------------------------------------------------------------


def environment():
    """The build environment both sides share: plain Cargo, no wrapper, no incremental artifacts."""
    for name in ("RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
        if os.environ.get(name):
            raise Refused(f"{name} is set, so a build could reuse another tree's artifacts; unset it")
    if "CARGO_ENCODED_RUSTFLAGS" in os.environ:
        raise Refused("CARGO_ENCODED_RUSTFLAGS is set, which overrides the remapped RUSTFLAGS; set RUSTFLAGS instead")
    # One end's limit (`server:1`, `client:1`) leaves every connection on the one-path route; a
    # limit on both would negotiate the one-path rows too, leaving no one-path route to count.
    paths = os.environ.get("KUIC_BENCH_MAX_PATHS", "")
    if paths:
        end, colon, count = paths.partition(":")
        if not colon:
            raise Refused(
                f"KUIC_BENCH_MAX_PATHS={paths} negotiates multipath on every row, so no one-path row is left to "
                "count; set `server:` or `client:` before it to advertise from one end, or unset it"
            )
        if end not in ("server", "client"):
            raise Refused(f"KUIC_BENCH_MAX_PATHS={paths} names neither `server:` nor `client:`")
        # The benches read it as a nonzero u8, and would panic on anything else after building
        if not (count.isdigit() and 1 <= int(count) <= 255):
            raise Refused(f"KUIC_BENCH_MAX_PATHS={paths} needs a path count from 1 to 255 after `{end}:`")
    env = dict(os.environ, MBX_DISABLE="1", CARGO_INCREMENTAL="0")
    cargo_home = os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")).rstrip("/")
    flags = os.environ.get("RUSTFLAGS", "")
    env["RUSTFLAGS"] = f"{flags + ' ' if flags else ''}--remap-path-prefix={cargo_home}=/cargo"
    return env


def target_root(tree):
    # Resolved against the tree, as Cargo resolves a relative one against its working directory.
    return tree / (os.environ.get("CARGO_TARGET_DIR") or "target")


def bench_only(paths):
    """Whether a commit touches nothing but benches, so it can apply to the base."""
    return bool(paths) and all(re.match(r"rs/[^/]+/benches/", path) for path in paths)


def touched_controls(paths):
    """The control prefixes whose code, or the build that compiles it, the change touched."""
    if any(path in BUILD_INPUTS or path.startswith(BUILD_DIRS) for path in paths):
        return set(CONTROLS)
    return {prefix for prefix, sources in CONTROLS.items() if any(source in paths for source in sources)}


@dataclass
class Sides:
    base: str  # the commit named or found
    counted: str  # the base actually measured: `base` plus the head's bench-only commits
    head: str
    dirty: bool
    applied: list = field(default_factory=list)
    unapplied: str = ""
    changed: list = field(default_factory=list)
    tree: Path | None = None  # a worktree of `counted`, for the native build


def resolve(base_arg, scratch):
    head = git("rev-parse", "HEAD")
    dirty = bool(git("status", "--porcelain", "--untracked-files=no"))
    if base_arg:
        base = git("rev-parse", "--verify", f"{base_arg}^{{commit}}")
    else:
        try:
            base = git("merge-base", "HEAD", "origin/main")
        except subprocess.CalledProcessError:
            raise Refused("no merge-base with origin/main; fetch it or pass --base") from None
    changed = git("diff", "--name-only", base).splitlines()
    sides = Sides(base=base, counted=base, head=head, dirty=dirty, changed=changed)

    tree = scratch / "base"
    git("worktree", "add", "--detach", str(tree), base)
    sides.tree = tree
    commits = git("rev-list", "--reverse", f"{base}..HEAD").split()
    bench = [c for c in commits if bench_only(git("diff-tree", "--no-commit-id", "--name-only", "-r", c).split())]
    if bench:
        identity = dict(os.environ, GIT_COMMITTER_NAME="kuic.py", GIT_COMMITTER_EMAIL="kuic.py@localhost")
        result = subprocess.run(
            ["git", "cherry-pick", "--allow-empty", *bench], cwd=tree, env=identity, capture_output=True, text=True
        )
        if result.returncode:
            subprocess.run(["git", "cherry-pick", "--abort"], cwd=tree, capture_output=True)
            sides.unapplied = result.stderr.strip().splitlines()[-1] if result.stderr.strip() else "conflict"
            log(
                f"the head's bench-only commits do not apply to the base ({sides.unapplied}); "
                "rows they add compare at the head only"
            )
        else:
            sides.counted = git("rev-parse", "HEAD", cwd=tree)
            sides.applied = bench
    return sides


# ---- Instructions -----------------------------------------------------------------------------


@dataclass
class Row:
    name: str
    base: int | None
    head: int | None
    bound: str = ""  # what the row is held to
    miss: bool = False
    # A negotiated row's one-path row at the head, shown beside it for information
    paired: "Row | None" = None

    @property
    def moved(self):
        return self.base is not None and self.head is not None and self.base != self.head

    @property
    def rose(self):
        """The row costs more than its base, which the PR explains."""
        return self.moved and self.head > self.base


def count(sides, scratch, env):
    report = scratch / "instructions.json"

    # instructions.sh remaps Cargo's home into RUSTFLAGS itself, as CI's count does, so it gets the
    # caller's own RUSTFLAGS back rather than the native builds' remapped ones.
    env = dict(env, RUSTFLAGS=os.environ.get("RUSTFLAGS", ""))

    def attempt():
        command = [ROOT / "sh/rs/instructions.sh", "compare", sides.counted, "--package", PACKAGE, "--report", report]
        run(command, stdout=sys.stderr, env=env)

    try:
        attempt()
    except subprocess.CalledProcessError as err:
        if not sides.applied:
            raise Refused(
                f"the instruction count failed (exit {err.returncode}): a side did not build or count; see above"
            ) from None
        # A bench-only commit can apply cleanly yet use code an earlier commit of the head added.
        log("the count failed with the head's bench-only commits on the base; counting without them")
        git("checkout", "--detach", sides.base, cwd=sides.tree)
        sides.counted, sides.applied, sides.unapplied = sides.base, [], "they do not build on the base"
        try:
            attempt()
        except subprocess.CalledProcessError as err:
            raise Refused(
                f"the instruction count failed (exit {err.returncode}): a side did not build or count; see above"
            ) from None
    return rows(json.loads(report.read_text()), touched_controls(sides.changed))


def row_id(name):
    """A swole row name without its target's path: `streams.rs::schedule::pop[groups_1_queued_1]`
    is `schedule::pop[groups_1_queued_1]`."""
    return name.split("::", 1)[1]


def local(name):
    """A swole row name from its target's file on: `rs/kuic/benches/streams.rs::schedule::pop[...]`
    is `streams.rs::schedule::pop[...]`."""
    path, rest = name.split("::", 1)
    return f"{path.rsplit('/', 1)[-1]}::{rest}"


def target(name):
    """The bench target a swole row name lives in."""
    return name.split("::", 1)[0].rsplit("/", 1)[-1].removesuffix(".rs")


def one_path(name):
    """The one-path row a `*_negotiated`, `*_negotiated4`, or `*_negotiated4_backup` row pairs with, or
    None for any other row: `endpoint.rs::endpoint_handshake::plaintext_negotiated` pairs with
    `...::plaintext`, and `receive.rs::receive_lease_counted_negotiated4_backup[read/...]` with
    `...::receive_lease_counted[read/...]`."""
    paired = NEGOTIATED_SUFFIX.sub("", name, count=1)
    return None if paired == name else paired


def rows(report, touched):
    """Each counted row's instructions both sides, judged against the bounds, and each negotiated
    row paired with its one-path row at the head, if both have one there."""
    result = []
    for name, sides in sorted(report["benchmarks"].items()):
        value = lambda side: sides.get(side, {}).get("instructions", {}).get("value")  # noqa: E731
        row = Row(name, value("base"), value("head"))
        control = next((prefix for prefix in CONTROLS if local(name).startswith(prefix)), None)
        if row.base is None or row.head is None:
            row.bound = "head only" if row.base is None else "removed"
        elif control and control not in touched:
            row.bound = "unmoved (control)"
            row.miss = row.moved
        else:
            row.bound = "reported"
        result.append(row)
    if not result:
        raise Refused("the count reported no kuic rows")
    by_name = {row.name: row for row in result}
    for row in result:
        paired = by_name.get(one_path(row.name))
        if row.head is not None and paired is not None and paired.head is not None:
            row.paired = paired
    return result


def inspect(name, base, env):
    """The hottest functions of one row whose instructions moved from `base`, largest changes first."""
    env = dict(env, RUSTFLAGS=os.environ.get("RUSTFLAGS", ""))  # As `count` passes it
    command = [ROOT / "sh/rs/instructions.sh", "inspect", name, base]
    text = run(command, stdout=subprocess.PIPE, text=True, env=env).stdout
    log(text)  # The table holds only functions; the source lines and assembly that moved are here
    return sorted((d for d in functions(text) if d[0]), key=lambda d: -abs(d[0]))


def functions(text):
    """Each function's change in instructions, from the function table `swole inspect` prints against a base."""
    header = "| function | cycles | instructions | code bytes |\n|---|---:|---:|---:|\n"
    _, found, table = text.partition(header)
    if not found:
        raise Refused("swole inspect printed no function table")
    result = []
    for line in table.split("\n\n", 1)[0].splitlines():
        # From the right, since a function's name can hold an escaped `|`
        name, _, instructions, _ = line.removeprefix("| ").removesuffix(" |").rsplit(" | ", 3)
        match = re.fullmatch(
            r"(?P<was>[\d,]+) → (?P<now>[\d,]+)(?: \(\S+%\))?|(?P<only>[\d,]+) \((?P<side>base|head), \w+\)",
            instructions,
        )
        if not match:
            raise Refused(f"swole inspect printed instructions this cannot read: {instructions}")
        value = lambda group: int(match[group].replace(",", ""))  # noqa: E731
        if match["side"]:
            delta = value("only") if match["side"] == "head" else -value("only")
        else:
            delta = value("now") - value("was")
        result.append((delta, name))
    return result


# ---- Code size --------------------------------------------------------------------------------


def build(tree, side, env):
    """Build the counted bench targets natively, in a target directory of this side's own."""
    # Under the head's target directory, so the base's build outlives the scratch worktree it built from.
    target = target_root(Path.cwd()) / f"kuic-perf-{side}"
    # Each tree's own path, like Cargo's home, leaves its binaries' data, not their code. The release
    # profile strips symbols, which attribution reads; stripping happens after linking, so the code is the same.
    side_env = dict(
        env, RUSTFLAGS=f"{env['RUSTFLAGS']} --remap-path-prefix={tree}=/moq", CARGO_PROFILE_BENCH_STRIP="none"
    )
    command = [
        "cargo",
        "bench",
        "--locked",
        "-p",
        PACKAGE,
        "--features",
        f"{PACKAGE}/_fuzz",
        "--no-run",
        "--message-format=json-render-diagnostics",
        "--target-dir",
        str(target),
    ]
    for name in TARGETS:
        command += ["--bench", name]
    log(f"building the {side}'s benches in {target}")
    result = subprocess.run(command, cwd=tree, env=side_env, stdout=subprocess.PIPE, text=True)
    if result.returncode:
        raise Refused(f"the {side} does not build its kuic benches (cargo exit {result.returncode}); see above")
    binaries = {}
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message.get("executable"):
            if message["target"]["name"] in TARGETS and "bench" in message["target"]["kind"]:
                binaries[message["target"]["name"]] = Path(message["executable"])
    return binaries


def text_size(binary):
    out = subprocess.run(["size", "-A", str(binary)], check=True, capture_output=True, text=True).stdout
    for line in out.splitlines():
        parts = line.split()
        if parts and parts[0] == ".text":
            return int(parts[1])
    raise Refused(f"{binary} has no .text section")


def symbols(binary):
    """Each kuic function's size, as `nm` reads the symbol build."""
    out = subprocess.run(
        ["nm", "-S", "-C", "--defined-only", str(binary)], check=True, capture_output=True, text=True
    ).stdout
    result = {}
    for line in out.splitlines():
        parts = line.split(" ", 3)
        if len(parts) == 4 and parts[2] in "tTwW" and "kuic" in parts[3]:
            name = re.sub(r"::h[0-9a-f]{16}$", "", parts[3])
            result[name] = result.get(name, 0) + int(parts[1], 16)
    return result


def bloat(base, head):
    """The functions whose size moved most between two builds of one bench."""
    a, b = symbols(base), symbols(head)
    deltas = [(b.get(n, 0) - a.get(n, 0), n) for n in set(a) | set(b)]
    return sorted((d for d in deltas if d[0]), key=lambda d: -abs(d[0]))[:15]


# ---- Hardware ---------------------------------------------------------------------------------


def cpus(text):
    result = set()
    for part in filter(None, text.strip().split(",")):
        first, _, last = part.partition("-")
        result.update(range(int(first), int(last or first) + 1))
    return result


def pick_cpu(requested):
    """One core of the fastest type, an isolated one where the host sets some aside, never CPU 0."""
    system = Path("/sys/devices/system/cpu")
    # Online, not this process's affinity, which leaves out the CPUs `isolcpus=` sets aside.
    allowed = cpus((system / "online").read_text())
    if requested is not None:
        if requested not in allowed:
            raise Refused(f"CPU {requested} is not online")
        return requested
    isolated = cpus((system / "isolated").read_text()) & allowed if (system / "isolated").exists() else set()
    pool = isolated or (allowed - {0}) or allowed

    def speed(cpu):
        path = system / f"cpu{cpu}/cpufreq/cpuinfo_max_freq"
        return int(path.read_text()) if path.exists() else 0

    fastest = max(map(speed, pool))
    # The last of the fastest type: interrupts and housekeeping favor the first CPUs.
    return max(cpu for cpu in pool if speed(cpu) == fastest)


def siblings(cpu):
    path = Path(f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list")
    return cpus(path.read_text()) - {cpu} if path.exists() else set()


class Watch:
    """How busy the pinned CPU's SMT siblings were since the pass started, which names why a pass was noisy."""

    def __init__(self, cpu):
        self.cpus = sorted(siblings(cpu))
        self.start = self.sample()

    def sample(self):
        times = {}
        for line in Path("/proc/stat").read_text().splitlines():
            name, *fields = line.split()
            if name.startswith("cpu") and name[3:].isdigit() and int(name[3:]) in self.cpus:
                values = list(map(int, fields))
                times[int(name[3:])] = (sum(values), values[3] + values[4])  # total, idle + iowait
        return times

    def describe(self):
        now = self.sample()
        parts = []
        for cpu in self.cpus:
            total = now[cpu][0] - self.start[cpu][0]
            idle = now[cpu][1] - self.start[cpu][1]
            if total:
                parts.append(f"CPU {cpu}, its SMT sibling, was {1 - idle / total:.0%} busy")
        return f" ({'; '.join(parts)})" if parts else ""


def perf_stat(binary, events, cpu, scratch):
    """One pinned `perf stat` run's counts by event, refusing any event the kernel multiplexed."""
    out = scratch / "perf.csv"
    subprocess.run(
        ["perf", "stat", "-x,", "-o", str(out), "-e", ",".join(events), "--", str(binary)],
        check=True,
        stdout=subprocess.DEVNULL,
        preexec_fn=lambda: os.sched_setaffinity(0, {cpu}),
        env=dict(os.environ, LC_ALL="C"),
    )
    return parse_perf(out.read_text(), events)


def parse_perf(text, events):
    counts = {}
    for line in text.splitlines():
        parts = line.split(",")
        if len(parts) < 5 or line.startswith("#"):
            continue
        value, event, running = parts[0], parts[2], parts[4]
        if value in ("<not counted>", "<not supported>"):
            raise Refused(f"perf could not count {event} on this host")
        if running and float(running) < 100.0:
            raise Refused(
                f"{event} ran {running}% of the time, multiplexed with other events: "
                "free a counter (the NMI watchdog holds one)"
            )
        counts[event] = float(value)
    missing = [e for e in events if e not in counts]
    if missing:
        raise Refused(f"perf reported no count for {', '.join(missing)}")
    return counts


@dataclass
class Figure:
    """One metric of one row, every copy of each side, judged against their A/A spread."""

    row: str
    metric: str
    base: list  # each base copy's median over repetitions
    head: list
    judged: bool = True

    @property
    def noise(self):
        return max(spread(self.base), spread(self.head))

    @property
    def change(self):
        return change(statistics.median(self.base), statistics.median(self.head))

    @property
    def miss(self):
        return self.judged and self.change > self.noise


def spread(values):
    return (max(values) - min(values)) / min(values) if min(values) > 0 else 0.0


def copies(binaries, n, scratch):
    """n copies of each side's bench binaries, each its own file so the kernel places its pages anew."""
    result = []
    for side in ("base", "head"):
        for i in range(n):
            directory = scratch / f"{side}-{i}"
            directory.mkdir()
            result.append(
                (side, {name: Path(shutil.copy2(path, directory / name)) for name, path in binaries[side].items()})
            )
    return result


def check_events():
    listed = subprocess.run(["perf", "list", "--no-desc"], capture_output=True, text=True).stdout
    for event in EVENTS + REPORTED:
        name = event.split(":")[0]
        if name.startswith("ic_cache_fill") and name not in listed:
            raise Refused(f"this CPU has no {name} event: the hardware pass counts AMD Zen's instruction-cache refills")


def counters(sets, cpu, repetitions, scratch, watch):
    """Cycles, refills, and branch misses per instruction for every counter target, A/A'd over the copies."""
    figures = []
    for bench in COUNTER_TARGETS:
        row = f"{bench} (every row once)"
        runs = {i: [] for i in range(len(sets))}
        reported = {}
        for repetition in range(repetitions):
            # Rotate which binary goes first, so none always runs on the coolest or warmest host.
            order = list(range(len(sets)))
            order = order[repetition % len(order) :] + order[: repetition % len(order)]
            for i in order:
                runs[i].append(perf_stat(sets[i][1][bench], EVENTS, cpu, scratch))
        for i, (_, binaries) in enumerate(sets):
            # A pass of its own, so it counts its own instructions.
            reported[i] = perf_stat(binaries[bench], REPORTED + ("instructions:u",), cpu, scratch)
        log(f"counted {row}")
        per = {
            "cycles/instruction": lambda c: c["cycles:u"] / c["instructions:u"],
            "icache refills/instruction": lambda c: (
                (c["ic_cache_fill_l2:u"] + c["ic_cache_fill_sys:u"]) / c["instructions:u"]
            ),
            "branch misses/instruction": lambda c: c["branch-misses:u"] / c["instructions:u"],
        }
        for metric, f in per.items():
            medians = {}
            for i, samples in runs.items():
                values = [f(c) for c in samples]
                if spread(values) > REPEAT_LIMIT and metric != "branch misses/instruction":
                    raise Refused(
                        f"{row}: repetitions of one binary spread {spread(values):.1%} in {metric}, "
                        f"past {REPEAT_LIMIT:.0%}: the host was not quiet{watch.describe()}"
                    )
                medians[i] = statistics.median(values)
            figures.append(
                side_figure(row, metric, sets, medians, judged=metric != "branch misses/instruction", watch=watch)
            )
        for event in REPORTED:
            medians = {i: reported[i][event] / reported[i]["instructions:u"] for i in runs}
            figures.append(
                side_figure(row, f"{event.split(':')[0]}/instruction", sets, medians, judged=False, watch=watch)
            )
    return figures


def side_figure(row, metric, sets, medians, judged, watch):
    figure = Figure(
        row,
        metric,
        [medians[i] for i, (side, _) in enumerate(sets) if side == "base"],
        [medians[i] for i, (side, _) in enumerate(sets) if side == "head"],
        judged,
    )
    if judged and figure.noise > AA_LIMIT:
        raise Refused(
            f"{row}: copies of one side spread {figure.noise:.1%} in {metric}, "
            f"past {AA_LIMIT:.0%}: the host was not quiet{watch.describe()}"
        )
    return figure


SWOLE_BENCH_SCHEMAS = (2, 3, 4, 5, 6)
SWOLE_VERDICTS = {"unchanged", "inconclusive", "slower", "faster", "unresolved"}
SWOLE_UNRESOLVED_REASONS = {"mixed_window", "short_per_call_window", "timer_changed", "throughput_changed"}


def finite_non_negative(number, label):
    if isinstance(number, bool) or not isinstance(number, (int, float)) or not math.isfinite(number) or number < 0:
        raise Refused(f"swole bench returned an invalid number for {label}: {number!r}")
    return float(number)


@dataclass
class Timed:
    """One row's time per call, `swole bench`'s paired change, flagged past 2%."""

    row: str
    base: float  # median nanoseconds per call
    head: float
    change: float | None  # head/base, absent for timer_changed
    lower: float | None
    upper: float | None
    verdict: str  # swole's: unchanged, inconclusive, slower, faster, or unresolved
    reason: str | None = None
    windows: dict = field(default_factory=dict)

    @property
    def miss(self):
        return self.verdict == "slower"


def timing(sides, env, scratch):
    """Each timing row's paired change, from one `swole bench` of the counted base against the head."""
    rows = scratch / "timing-rows.txt"
    rows.write_text("".join(f"{name}\n" for name in TIMING_ROWS))
    report = scratch / "timing.json"
    targets = sorted({target(name) for name in TIMING_ROWS})
    command = ["nix", "run", f"{ROOT}#swole", "--", "bench", sides.counted]
    command += ["--benchmarks", rows, "--report", report, "--", "--locked", "-p", PACKAGE]
    command += ["--features", f"{PACKAGE}/_fuzz"]
    command += [arg for name in targets for arg in ("--bench", name)]
    # swole holds its host-wide bench lock, pins one CPU, and times both sides in pairs; the head is this checkout.
    run(command, stdout=sys.stderr, env=env)
    return timed(json.loads(report.read_text()))


def timed(report):
    if not isinstance(report, dict):
        raise Refused("swole bench report is not a JSON object")
    schema = report.get("schema_version")
    if isinstance(schema, bool) or schema not in SWOLE_BENCH_SCHEMAS:
        raise Refused(f"swole bench report has unsupported schema_version: {schema!r}")
    if "mode" in report and report["mode"] != "bench":
        raise Refused(f"swole bench report has unexpected mode: {report['mode']!r}")
    for field_name in ("clock_resolution_ns", "clock_overhead_ns"):
        if field_name in report:
            finite_non_negative(report[field_name], field_name)
    benchmarks = report.get("benchmarks")
    if not isinstance(benchmarks, dict):
        raise Refused("swole bench report has no benchmarks map")
    figures = []
    for name in TIMING_ROWS:
        benchmark = benchmarks.get(name)
        if not isinstance(benchmark, dict):
            raise Refused(f"swole bench reported no benchmark for {name}")
        change = benchmark.get("change")
        if not isinstance(change, dict) or "verdict" not in change:
            raise Refused(f"swole bench paired no change with a verdict for {name}")
        verdict = change["verdict"]
        if verdict not in SWOLE_VERDICTS:
            raise Refused(f"swole bench returned an unknown verdict for {name}: {verdict!r}")
        reason = change.get("reason")
        if verdict == "unresolved":
            if reason not in SWOLE_UNRESOLVED_REASONS:
                raise Refused(f"swole bench returned an unknown unresolved reason for {name}: {reason!r}")
        elif reason is not None:
            raise Refused(f"swole bench returned unexpected reason for {name} ({verdict!r}): {reason!r}")

        bound_keys = ("value", "lower", "upper")
        present = [key for key in bound_keys if key in change]
        if verdict == "unresolved" and reason == "timer_changed" and not present:
            val = low = high = None
        else:
            if len(present) != len(bound_keys):
                raise Refused(f"swole bench returned incomplete change bounds for {name}")
            val = finite_non_negative(change["value"], f"{name}.change.value")
            low = finite_non_negative(change["lower"], f"{name}.change.lower")
            high = finite_non_negative(change["upper"], f"{name}.change.upper")
            if low > high:
                raise Refused(f"swole bench returned inverted change bounds for {name}: {low} > {high}")

        sides = {}
        for side in ("base", "head"):
            side_data = benchmark.get(side)
            time_data = side_data.get("time") if isinstance(side_data, dict) else None
            if not isinstance(time_data, dict) or "value" not in time_data:
                raise Refused(f"swole bench reported no {side} time for {name}")
            if "unit" in time_data and time_data["unit"] != "ns":
                raise Refused(f"swole bench reported unexpected {side} time unit for {name}: {time_data['unit']!r}")
            sides[side] = finite_non_negative(time_data["value"], f"{name}.{side}.time")

        windows = benchmark.get("windows", {})
        if not isinstance(windows, dict):
            raise Refused(f"swole bench returned malformed windows for {name}: {windows!r}")

        figures.append(
            Timed(
                row_id(name),
                sides["base"],
                sides["head"],
                val,
                low,
                high,
                verdict,
                reason,
                windows,
            )
        )
    return figures


def relay(sides):
    """The paired QUIC relay rounds, head against base and, for their A/A, head against its own commit."""
    return judge_relay(relay_rounds(sides.base), relay_rounds(sides.head))


def relay_rounds(base):
    env = dict(os.environ, BENCH_TRANSPORTS="quic")
    # run.sh measures the checkout it lives in, which is the head's.
    result = subprocess.run([Path.cwd() / "bench/run.sh", base], env=env, stdout=subprocess.PIPE, text=True)
    sys.stderr.write(result.stdout)
    if result.returncode:
        raise Refused(f"the relay rounds failed (exit {result.returncode}); see above")
    return relay_cases(result.stdout)


def relay_cases(output):
    """Each case's CPU per frame: (median paired change, lowest, highest, whether every pair agreed on its sign)."""
    cases = {}
    for line in output.splitlines():
        match = re.match(r"(\S+): (\{.*\})$", line)
        if not match:
            continue
        metric = json.loads(match[2]).get("metrics", {}).get("cpu_us_per_frame")
        if metric is None:
            continue
        if metric.get("delta_pct") is None:
            raise Refused(f"{match[1]}: the relay rounds have no CPU per frame ({metric.get('status')})")
        low, high = metric["range_pct"]
        cases[match[1]] = (metric["delta_pct"], low, high, metric["status"] == "consistent sign")
    if not cases:
        raise Refused("the relay rounds reported no CPU per frame")
    return cases


def judge_relay(rounds, aa):
    """A case misses when every pair finds it slower, by more than its A/A's widest pair."""
    result = []
    for case, (delta, low, high, consistent) in sorted(rounds.items()):
        if case not in aa:
            raise Refused(f"the relay A/A has no {case}")
        _, aa_low, aa_high, _ = aa[case]
        noise = max(abs(aa_low), abs(aa_high))
        result.append((case, delta, low, high, noise, consistent and low > 0 and delta > noise))
    return result


# ---- Lock -------------------------------------------------------------------------------------


def lock():
    """Hold the host's benchmark lock for the rest of this process (bench/lock.sh)."""
    if os.environ.get("BENCH_LOCK_HELD"):
        return
    fd = os.open("/tmp/moq-bench.lock", os.O_RDWR | os.O_CREAT, 0o644)
    subprocess.run(
        [sys.executable, ROOT / "bench/lock.py", "/tmp/moq-bench.lock", str(fd), str(os.getpid()), *sys.argv],
        check=True,
        pass_fds=[fd],
    )
    os.environ["BENCH_LOCK_HELD"] = "1"


# ---- Report -----------------------------------------------------------------------------------


def host():
    model = next(
        (
            line.split(":", 1)[1].strip()
            for line in Path("/proc/cpuinfo").read_text().splitlines()
            if line.startswith("model name")
        ),
        "unknown CPU",
    )
    return f"{os.uname().nodename} ({model})"


def row_verdict(row):
    """A counted row's last column: a miss fails the run, and a rise is the PR's to explain."""
    return "**miss**" if row.miss else "rose" if row.rose else "ok"


def markdown(sides, counted, sizes, hardware, relays, attribution, command):
    lines = ["### kuic performance", ""]
    base = sides.base[:12] + (
        f" + {len(sides.applied)} bench-only commit(s) as {sides.counted[:12]}" if sides.applied else ""
    )
    lines += [
        f"- Base: {base}",
        f"- Head: {sides.head[:12]}{' (dirty tree)' if sides.dirty else ''}",
        f"- Host: {host()}",
        f"- Command: `{command}`",
    ]
    if sides.unapplied:
        lines.append(
            f"- The head's bench-only commits did not apply to the base ({sides.unapplied}); "
            "rows they add are head only"
        )
    moved = [r for r in counted if r.moved or r.miss or r.base is None or r.head is None]
    lines += ["", f"#### Instructions ({len(counted)} rows, {len(moved)} moved)", ""]
    if moved:
        lines += ["| row | base | head | change | bound | |", "|---|---:|---:|---:|---|---|"]
        for r in moved:
            delta = pct(change(r.base, r.head)) if r.base and r.head is not None else ""
            lines.append(
                f"| {target(r.name)}: {row_id(r.name)} | {r.base or ''} | {r.head or ''} | {delta} | "
                f"{r.bound} | {row_verdict(r)} |"
            )
    else:
        lines.append("No row moved.")
    negotiated = [r for r in counted if r.paired is not None]
    if negotiated:
        lines += [
            "",
            "#### Negotiated multipath (head, against the one-path row; information only)",
            "",
            "| row | one-path | negotiated | ratio |",
            "|---|---:|---:|---:|",
        ]
        for r in negotiated:
            lines.append(
                f"| {target(r.name)}: {row_id(r.name)} | {r.paired.head} | {r.head} | "
                f"{pct(change(r.paired.head, r.head))} |"
            )
    if sizes:
        lines += ["", "#### Code size (`.text`)", "", "| bench | base | head | change |", "|---|---:|---:|---:|"]
        for name, (a, b) in sorted(sizes.items()):
            lines.append(f"| {name} | {a} | {b} | {pct(change(a, b))} |")
    if hardware is not None:
        lines += [
            "",
            f"#### Hardware (CPU {hardware['cpu']}, {hardware['copies']} copies a side, "
            f"{hardware['repetitions']} repetitions)",
            "",
            "| row | metric | base | head | change | A/A | |",
            "|---|---|---:|---:|---:|---:|---|",
        ]
        for f in hardware["figures"]:
            verdict = ("**miss**" if f.miss else "ok") if f.judged else "reported"
            lines.append(
                f"| {f.row} | {f.metric} | {statistics.median(f.base):.4g} | {statistics.median(f.head):.4g} | "
                f"{pct(f.change)} | ±{f.noise:.2%} | {verdict} |"
            )
        lines += [
            "",
            "#### Time per call (`swole bench`, paired)",
            "",
            "| row | base ns | head ns | change | 95% interval | verdict |",
            "|---|---:|---:|---:|---:|---|",
        ]
        for t in hardware["timed"]:
            verdict = t.verdict
            if t.reason:
                verdict += f" ({t.reason})"
            if t.windows:
                summary = ", ".join(
                    f"{side}: {window.get('window', 'unknown')}"
                    + (f" ({', '.join(window.get('reasons', []))})" if window.get("reasons") else "")
                    for side, window in t.windows.items()
                )
                verdict += f" [{summary}]"
            if t.miss:
                verdict = f"**{verdict}**"
            change_text = "-" if t.change is None else pct(t.change - 1)
            interval_text = "-" if t.lower is None or t.upper is None else f"{pct(t.lower - 1)} to {pct(t.upper - 1)}"
            lines.append(f"| {t.row} | {t.base:.4g} | {t.head:.4g} | {change_text} | {interval_text} | {verdict} |")
    elif sizes:
        lines += ["", "Hardware: skipped, since no count and no `.text` moved."]
    if relays:
        lines += [
            "",
            "#### Relay over QUIC (CPU µs per frame, paired rounds)",
            "",
            "| case | median | range | A/A | |",
            "|---|---:|---:|---:|---|",
        ]
        for case, delta, low, high, noise, miss in relays:
            verdict = "**miss**" if miss else "ok"
            lines.append(f"| {case} | {delta:+.2f}% | {low:+.2f}% to {high:+.2f}% | ±{noise:.2f}% | {verdict} |")
    for title, rows_ in attribution:
        if not rows_:
            continue
        lines += ["", f"#### {title}", "", "| change | function |", "|---:|---|"]
        lines += [f"| {d:+} | `{n}` |" for d, n in rows_]
    return "\n".join(lines) + "\n"


# ---- Main -------------------------------------------------------------------------------------


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=("count", "compare"))
    parser.add_argument("--base", help="the base commit (default: the merge-base with origin/main)")
    parser.add_argument("--hardware", action="store_true", help="run the hardware pass even when nothing moved")
    parser.add_argument("--copies", type=int, default=3, help="copies of each side's binaries for the A/A (default 3)")
    parser.add_argument("--repetitions", type=int, default=10, help="perf stat runs of each copy and row (default 10)")
    parser.add_argument("--cpu", type=int, help="the CPU every hardware run pins to (default: the last of the fastest)")
    parser.add_argument("--out", type=Path, help="also write the Markdown here")
    args = parser.parse_args(argv)
    if args.copies < 2 or args.repetitions < 3:
        parser.error("an A/A needs at least 2 copies a side and 3 repetitions")
    command = "bench/kuic.py " + " ".join(argv if argv is not None else sys.argv[1:])

    scratch = Path(tempfile.mkdtemp(prefix="kuic-perf-"))
    sides = None
    try:
        env = environment()
        if args.mode == "compare":
            # Its builds and counts would load the host under another session's hardware pass.
            lock()
        sides = resolve(args.base, scratch)
        counted = count(sides, scratch, env)
        missed = [r for r in counted if r.miss]
        sizes, hardware, relays, attribution = {}, None, [], []
        binaries = {}
        # A miss is attributed in either mode, so the native builds run for one in `count` too.
        if args.mode == "compare" or missed:
            binaries = {"base": build(sides.tree, "base", env), "head": build(Path.cwd(), "head", env)}
        both = [name for name in TARGETS if name in binaries.get("base", {}) and name in binaries.get("head", {})]
        for bench in sorted({target(r.name) for r in missed} & set(both)):
            # The bench's worst miss stands for it, since each row is inspected in a run of its own.
            worst = max((r for r in missed if target(r.name) == bench), key=lambda r: abs(change(r.base, r.head)))
            attribution.append(
                (f"Instructions by function, {local(worst.name)} (SwoleSim)", inspect(worst.name, sides.counted, env))
            )
        if args.mode == "compare":
            sizes = {name: (text_size(binaries["base"][name]), text_size(binaries["head"][name])) for name in both}
            moved = any(r.moved for r in counted) or any(a != b for a, b in sizes.values())
            if moved or args.hardware:
                if sides.dirty:
                    raise Refused("the relay A/A runs the head's commit against itself; commit the working tree first")
                check_events()
                cpu = pick_cpu(args.cpu)
                log(f"hardware pass on CPU {cpu}, its SMT siblings {sorted(siblings(cpu)) or 'none'} left idle")
                sets = copies(binaries, args.copies, scratch)
                watch = Watch(cpu)
                figures = counters(sets, cpu, args.repetitions, scratch, watch)
                hardware = dict(
                    cpu=cpu,
                    copies=args.copies,
                    repetitions=args.repetitions,
                    figures=figures,
                    timed=timing(sides, env, scratch),
                )
                relays = relay(sides)
        hardware_misses = sum(f.miss for f in hardware["figures"] + hardware["timed"]) if hardware else 0
        if missed or hardware_misses:
            for bench in both:
                attribution.append(
                    (f"Size by function, {bench} (bytes)", bloat(binaries["base"][bench], binaries["head"][bench]))
                )
        text = markdown(sides, counted, sizes, hardware, relays, attribution, command)
        print(text, end="")
        if args.out:
            args.out.write_text(text)
        misses = len(missed) + hardware_misses + sum(c[5] for c in relays)
        if misses:
            log(f"{misses} figure(s) outside their bound")
            return 1
        return 0
    except (Refused, subprocess.SubprocessError, OSError) as why:
        # A step that failed measured nothing, so it refuses rather than reading as a miss.
        log(f"refused: {why}")
        return 2
    finally:
        if sides and sides.tree:
            subprocess.run(["git", "worktree", "remove", "--force", str(sides.tree)], capture_output=True)
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
