#!/usr/bin/env python3
"""Capture a relay profile: mutex waits or CPU stacks with perf, or jemalloc heap snapshots."""

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import time
import urllib.request
from collections import Counter
from pathlib import Path

EVENT = "context-switches"
# TEMPORARY: `moq-quic` is the Tokio workers' name before the kuic rename, for a paired base that predates it.
WORKER = re.compile(r"(?:moq-uring|moq-quic|kuic)-[0-9]+")
# The relay's own runtime, moq-tokio's fallback, then the main thread, which polls the origin driver.
# Blocking pool threads share the first name and may sleep, exit or run only runtime code in any
# window, which says nothing about the capture.
SHARED = re.compile(r"tokio-rt-worker|moq-tokio|moq-relay")
# The blocking call itself: std's futex wrapper or glibc's (allocator, pthread).
BLOCKED = re.compile(r"futex_wait|futex_abstimed_wait|lll_lock_wait")
# kio::Lock is a parking_lot mutex, beside std ones; condvar, allocator and parking waits are
# separate. An inlined std frame carries only its short name. parking_lot never inlines its own,
# and its internal WordLock has a lock_slow too.
MUTEX = re.compile(r"(?:\bMutex>?::|^)lock_contended$|\bRawMutex>?::lock_slow$")
HEADER = re.compile(r"\s*(\d+)\s+(\d+)\.(\d+):\s+(.*)")
FRAME = re.compile(r"\s+[0-9a-f]+\s+(.*?)\s+\((.*)\)$")
RESOLVED = re.compile(r"\bmoq_|\bkio::")
CPU_EVENT = "cpu-clock"
# Off the 1 kHz tick, so sampling does not run in lockstep with periodic timers.
FREQUENCY = 999
# Both perf modes sample in kernel context (paranoid <= 1): a switch-out happens there, and
# without kernel samples, time in sendmsg and recvmsg would vanish from CPU stacks. Their
# per-thread ring buffers exceed the locked-memory limit unless paranoid is -1.
SETUP = "sudo sysctl -w kernel.perf_event_paranoid=-1"
SNAPSHOTS = ["before", "steady-start", "steady-end", "teardown"]
# How long an idle workload's connection count must hold before it is measured, and the churn
# window at the end of that. RSS is flat 3 s after the last connect; past the relay's 10 s idle
# timeout, every connection counted has also proven itself alive.
SETTLE = 15
IDLE_WINDOW = 5


class Ambiguous(ValueError):
    """The window saw too little of a thread to measure it, though its records are sound."""


def require(mode):
    """Refuse a capture this host cannot take, naming the setup that would allow it."""
    if mode == "heap":
        if not shutil.which("jeprof"):
            raise ValueError("heap profiles need jeprof; run through nix develop")
        return
    paranoid = int(Path("/proc/sys/kernel/perf_event_paranoid").read_text())
    if mode == "instructions":
        # perf can silently select user-only events. Probe the actual PMU and
        # buffers separately in instructions.py after checking kernel access.
        if paranoid > 1:
            raise ValueError(f"instructions need kernel samples (perf_event_paranoid={paranoid}); use a host at <= 1")
        return
    if paranoid != -1:
        raise ValueError(
            f"perf needs kernel samples and unlimited buffers (perf_event_paranoid={paranoid}); run:\n{SETUP}"
        )


def parse(text, kernel=False):
    """Split `perf script` output into (tid, nanoseconds, event, innermost-first frames) records.

    Kernel frames are dropped; with `kernel`, a sample taken in the kernel keeps a `[kernel]` leaf.
    """
    records, frames = [], None
    for line in text.splitlines():
        if match := HEADER.match(line):
            tid, seconds, fraction, event = match.groups()
            frames = []
            nanoseconds = int(seconds) * 1_000_000_000 + int(fraction.ljust(9, "0"))
            event = event.strip().rstrip(":")
            # A dropped switch would silently shorten or lose a wait.
            if event.startswith("PERF_RECORD_LOST"):
                raise ValueError(f"perf dropped events ({event}); the recording is incomplete")
            records.append((tid, nanoseconds, event, frames))
        elif frames is not None and (match := FRAME.match(line)):
            symbol, dso = match.groups()
            # Kernel frames all show the scheduler; the user stack names the wait.
            if not dso.startswith("["):
                frames.append(re.sub(r"\+0x[0-9a-f]+$", "", symbol))
            elif kernel and not frames and dso.startswith("[kernel"):
                frames.append("[kernel]")
    return records


def waits(records, end):
    """Pair each switch-out stack with the thread's next switch-in for an exact off-CPU duration."""
    pending, result = {}, []
    for tid, at, event, frames in records:
        if event == EVENT:
            pending[tid] = (at, frames)
        elif event.startswith("PERF_RECORD_SWITCH IN") and tid in pending:
            start, stack = pending.pop(tid)
            result.append((tid, at - start, stack))
    # A wait still open when recording stops counts up to the end of the window.
    result.extend((tid, end - start, stack) for tid, (start, stack) in pending.items())
    return result


def classify(stack):
    """An off-CPU interval is a mutex wait only when blocked in the futex under a contended lock."""
    if not any(BLOCKED.search(frame) for frame in stack):
        return "other"
    return "mutex" if any(MUTEX.search(frame) for frame in stack) else "futex"


def measure(tid, records, intervals, start, end):
    """One thread's CPU time and off-CPU waits in the window, or None without switch records."""
    own = [(at, event) for owner, at, event, _ in records if owner == tid]
    switches = [(at, event.startswith("PERF_RECORD_SWITCH IN")) for at, event in own if event != EVENT]
    if not switches:
        return None
    mine = [(wait, stack) for owner, wait, stack in intervals if owner == tid]
    if not mine:
        raise Ambiguous("has switch records but no sampled switch-out")
    # The first switch-out means the worker was running at the window start.
    running, last, sampled, cpu = not switches[0][1], start, None, 0
    for at, event in own:
        if event == EVENT:
            # waits() starts the off-CPU interval at the sample, which precedes the sideband OUT.
            if running:
                sampled = at
            continue
        entering = event.startswith("PERF_RECORD_SWITCH IN")
        if entering == running:
            # An identical observation contributes no new interval. Distinct timestamps still refuse.
            if at == last:
                continue
            raise ValueError("has nonalternating switch records")
        if running:
            cpu += (at if sampled is None else sampled) - last
        running, last, sampled = entering, at, None
    if running:
        cpu += end - last
    if cpu <= 0:
        raise Ambiguous("has no recorded CPU interval")
    return cpu, mine


def reduce(names, records, before, after):
    """Sum waits and on-CPU intervals within the same recorded switch window."""
    records = sorted(
        (row for row in records if row[2] == EVENT or row[2].startswith("PERF_RECORD_SWITCH ")), key=lambda row: row[1]
    )
    if not records or records[0][1] == records[-1][1]:
        raise ValueError("no recorded switch window")
    start, end = records[0][1], records[-1][1]
    intervals = waits(records, end)
    workers, idle, ambiguous, folded = {}, [], [], Counter()
    resolved = False
    for tid, name in names.items():
        shared = SHARED.fullmatch(name)
        try:
            # Its last record would read as running to the end of the window.
            if tid not in before or tid not in after:
                raise Ambiguous("exited during the capture")
            measured = measure(tid, records, intervals, start, end)
            # Schedstat spans perf startup too, so an advance cannot prove CPU in this window.
            if measured is None and after[tid] != before[tid]:
                raise Ambiguous("has no switch records; CPU in the window is ambiguous")
        except ValueError as error:
            if not (shared and isinstance(error, Ambiguous)):
                raise ValueError(f"worker {name} ({tid}) {error}") from error
            ambiguous.append(name)
            continue
        if measured is None:
            idle.append(name)
            continue
        cpu, mine = measured
        found = any(RESOLVED.search(frame) for _, stack in mine for frame in stack)
        resolved |= found
        if not found and not shared:
            raise ValueError(
                f"worker {name} ({tid}) has no resolved MoQ frames; build with the profiling profile and frame pointers"
            )
        total = Counter()
        for wait, stack in mine:
            kind = classify(stack)
            total[kind] += wait
            if kind == "mutex":
                folded[";".join(reversed(stack))] += wait // 1000
        workers[tid] = {
            "comm": name,
            "switches": len(mine),
            "cpu_ns": cpu,
            "mutex_wait_ns": total["mutex"],
            "other_futex_wait_ns": total["futex"],
            "other_off_cpu_ns": total["other"],
            "mutex_wait_per_cpu": total["mutex"] / cpu,
        }
    if not workers:
        raise ValueError("no worker ran during the window")
    if not resolved:
        raise ValueError("no worker has resolved MoQ frames; build with the profiling profile and frame pointers")
    return {
        "version": 4,
        "window_ns": end - start,
        "workers": workers,
        "idle": sorted(idle),
        "ambiguous": sorted(ambiguous),
        "scope": "exact off-CPU time blocked in a futex under a contended mutex; spinning is excluded",
    }, folded


def schedstat(pid, tids):
    """Each thread's CPU time, leaving out any that exited."""
    times = {}
    for tid in tids:
        try:
            times[tid] = int((Path("/proc") / str(pid) / "task" / tid / "schedstat").read_text().split()[0])
        except FileNotFoundError:
            pass
    return times


def perf_script(data, *args, inline=True):
    # Symbols come from the local binaries; never wait on a debuginfod server.
    return subprocess.run(
        [
            "perf",
            "script",
            "-i",
            str(data),
            *args,
            "--show-lost-events",
            "--inline" if inline else "--no-inline",
            "--ns",
            "-F",
            "tid,time,event,ip,sym,dso",
        ],
        capture_output=True,
        text=True,
        check=True,
        env=dict(os.environ, DEBUGINFOD_URLS=""),
    ).stdout


def lock(pid, delay, duration, directory):
    """Record one steady window of worker switch-outs, then symbolize after the relay is released."""
    require("lock")
    directory.mkdir(parents=True, exist_ok=True)
    time.sleep(delay)
    names = {tid: name for tid, name in threads(pid).items() if WORKER.fullmatch(name) or SHARED.fullmatch(name)}
    if not names:
        raise ValueError(f"PID {pid} has no moq-uring-N, kuic-N or Tokio runtime workers")
    data = directory / "perf.data"
    before = schedstat(pid, names)
    # A period of 1 samples every switch-out. The sample fires in the outgoing thread, so -p
    # never sees a worker's switch-in; --switch-events records it. glibc's syscall wrapper
    # keeps no frame pointer, so frame-pointer unwinding drops its caller, the contended lock;
    # DWARF unwinding keeps it. Switch timestamps bound CPU and open waits alike.
    # The default 512 KiB buffer drops samples at 16 workers; 2 MiB does not.
    subprocess.run(
        [
            "perf",
            "record",
            "--quiet",
            "--no-buildid-cache",
            "-e",
            EVENT,
            "-c",
            "1",
            "--call-graph",
            "dwarf",
            "--switch-events",
            "-k",
            "monotonic",
            "-m",
            "2M",
            "-p",
            str(pid),
            "-o",
            str(data),
            "--",
            "sleep",
            str(duration),
        ],
        check=True,
    )
    after = schedstat(pid, names)
    result, folded = reduce(names, parse(perf_script(data, "--show-switch-events")), before, after)
    (directory / "lock.json").write_text(json.dumps(result, indent=2) + "\n")
    (directory / "mutex.folded").write_text("".join(f"{stack} {count}\n" for stack, count in folded.most_common()))


def threads(pid):
    names = {}
    for task in (Path("/proc") / str(pid) / "task").iterdir():
        try:
            names[task.name] = (task / "comm").read_text().strip()
        except FileNotFoundError:
            pass
    return names


def fold(names, records, seconds):
    """Count CPU samples per relay thread and fold their stacks under the thread's role."""
    samples = [(tid, frames) for tid, _, event, frames in records if event.startswith(CPU_EVENT)]
    if not samples:
        raise ValueError("perf recorded no CPU samples for the relay")
    if not any(RESOLVED.search(frame) for _, frames in samples for frame in frames):
        raise ValueError("no CPU sample has resolved MoQ frames; build with the profiling profile and frame pointers")
    threads, folded = Counter(), Counter()
    for tid, frames in samples:
        name = names.get(tid, f"tid-{tid}")
        threads[name] += 1
        # Workers share a role, so kuic-0..N fold into one kuic tower.
        folded[";".join([re.sub(r"-[0-9]+$", "", name), *reversed(frames)])] += 1
    return {
        "version": 1,
        "event": CPU_EVENT,
        "frequency_hz": FREQUENCY,
        "window_s": seconds,
        "samples": len(samples),
        "sampled_cores": len(samples) / FREQUENCY / seconds,
        "threads": dict(threads.most_common()),
        "scope": "every relay thread, user and kernel time; kernel time is a [kernel] leaf under its user stack",
    }, folded


def cpu(pid, delay, duration, directory):
    """Sample every relay thread's CPU stacks for one steady window."""
    require("cpu")
    directory.mkdir(parents=True, exist_ok=True)
    time.sleep(delay)
    data = directory / "perf.data"
    names = threads(pid)
    # Frame pointers, unlike lock waits' DWARF stacks, keep a 999 Hz capture small enough not
    # to drop samples. A frameless libc leaf (memcpy, sendmsg) hides only its direct caller.
    subprocess.run(
        [
            "perf",
            "record",
            "--quiet",
            "--no-buildid-cache",
            "-e",
            CPU_EVENT,
            "-F",
            str(FREQUENCY),
            "--call-graph",
            "fp",
            "-p",
            str(pid),
            "-o",
            str(data),
            "--",
            "sleep",
            str(duration),
        ],
        check=True,
    )
    # Name threads spawned during the window too; one that already exited keeps its TID.
    names.update(threads(pid))
    result, folded = fold(names, parse(perf_script(data), kernel=True), duration)
    result["pid"] = pid
    (directory / "cpu.json").write_text(json.dumps(result, indent=2) + "\n")
    (directory / "cpu.folded").write_text("".join(f"{stack} {count}\n" for stack, count in folded.most_common()))


def catches_usr1(pid):
    """Whether the relay installed its SIGUSR1 handler; the default action would kill it."""
    status = (Path("/proc") / str(pid) / "status").read_text()
    caught = int(re.search(r"^SigCgt:\s*([0-9a-f]+)$", status, re.M).group(1), 16)
    return bool(caught >> (signal.SIGUSR1 - 1) & 1)


def holds(pid, path):
    """Whether the process still has PATH open."""
    for fd in (Path("/proc") / str(pid) / "fd").iterdir():
        try:
            if os.readlink(fd) == str(path):
                return True
        except FileNotFoundError:
            pass
    return False


def poll(condition, timeout, failure):
    deadline = time.monotonic() + timeout
    while not condition():
        if time.monotonic() > deadline:
            raise ValueError(failure)
        time.sleep(0.01)


def sessions(url):
    with urllib.request.urlopen(url, timeout=5) as response:
        return len(json.load(response)["sessions"])


def snapshot(pid, directory, labels, delay, interval, settled=None):
    """Signal one jemalloc heap dump per label and keep each once the relay has closed it.

    With `settled`, a relay's /sessions URL, wait until the relay has dropped every session first.
    """
    time.sleep(delay)
    if settled:
        # Past the relay's 10 s default idle timeout, a session no close ended.
        poll(lambda: sessions(settled) == 0, 15, f"the relay still holds sessions after the load ended ({settled})")
    for index, label in enumerate(labels):
        if index:
            time.sleep(interval)
        poll(
            lambda: catches_usr1(pid),
            5,
            f"PID {pid} never installed its SIGUSR1 handler; build with moq-relay/jemalloc",
        )
        existing = set(directory.glob("jeprof.*.heap"))
        os.kill(pid, signal.SIGUSR1)
        dumped = []
        poll(
            lambda: dumped.extend(set(directory.glob("jeprof.*.heap")) - existing) or dumped,
            10,
            f"no heap dump appeared in {directory}; the relay needs MALLOC_CONF=prof:true",
        )
        poll(lambda: not holds(pid, dumped[0].resolve()), 10, f"the relay never finished writing {dumped[0]}")
        at = time.monotonic_ns()
        dumped[0].rename(directory / f"{label}.heap")
        with (directory / "snapshots.tsv").open("a") as log:
            log.write(f"{label}\t{at}\n")


def resident(pid):
    """RSS from walking the page tables; /proc status batches its counters per CPU, off by megabytes."""
    rollup = (Path("/proc") / str(pid) / "smaps_rollup").read_text()
    return int(re.search(r"^Rss:\s+(\d+) kB$", rollup, re.M).group(1)) * 1024


def established(stats):
    """The generator's (timestamp_ms, live connection count) samples, without a line it is still writing."""
    lines = stats.read_text().splitlines(keepends=True) if stats.exists() else []
    rows = [json.loads(line) for line in lines if line.endswith("\n")]
    return [(row["timestamp_ms"], row["connections"]["established"]) for row in rows]


def held(samples):
    """The latest connection count, when it was reached, and the seconds since; none yet is no hold."""
    if not samples or not samples[-1][1]:
        return 0, None, 0
    at, count = samples[-1]
    since = at
    for earlier, value in reversed(samples):
        if value != count:
            break
        since = earlier
    return count, since, (at - since) / 1000


def idle(pid, directory, stats, url, dumps=None):
    """Measure the relay once the last connect has settled, over the connections it really holds.

    With DUMPS, the heap snapshot directory, also bound a churn window ending at the measurement.
    """
    path = directory / "idle.json"
    report = json.loads(path.read_text())
    # The ramp is 10 s; a count still moving a minute later never settles.
    deadline = time.monotonic() + 60 + SETTLE
    dumped = None
    while (hold := held(established(stats)))[2] < SETTLE:
        count, since, seconds = hold
        if time.monotonic() > deadline:
            raise ValueError(f"the connection count never held for {SETTLE} s (last {count})")
        # A late connect starts a new hold, whose window must not count that handshake as churn.
        if dumps and seconds >= SETTLE - IDLE_WINDOW and dumped != since:
            snapshot(pid, dumps, ["steady-start"], 0, 0)
            dumped = since
        time.sleep(0.25)
    # Ahead of the dump and the session list, which both allocate.
    report["rss_bytes"]["steady-end"] = resident(pid)
    if dumps:
        snapshot(pid, dumps, ["steady-end"], 0, 0)
    live, (count, _, seconds) = sessions(url), held(established(stats))
    if live != count or seconds < SETTLE:
        raise ValueError(f"connections changed while measuring: the relay holds {live}, the generator {count}")
    rss = report["rss_bytes"]
    report.update(connections=live, rss_bytes_per_connection=(rss["steady-end"] - rss["before"]) / live)
    path.write_text(json.dumps(report, indent=2) + "\n")


def jeprof(binary, dump, *args):
    return subprocess.run(["jeprof", *args, str(binary), str(dump)], capture_output=True, text=True, check=True).stdout


def collapsed(binary, dump, *args):
    """Folded stacks, without those a --base cancelled out or freed."""
    output = jeprof(binary, dump, "--collapsed", *args)
    return "".join(line for line in output.splitlines(keepends=True) if int(line.rsplit(" ", 1)[1]) > 0)


def total(binary, dump, *args):
    """jeprof's total for one sample type, scaled up from jemalloc's sampled allocations."""
    output = jeprof(binary, dump, "--text", "--show_bytes", *args)
    if not (match := re.search(r"^Total: (\d+)", output, re.M)):
        # It prints none when the base cancels every sample, as an idle relay's window may.
        if any(arg.startswith("--base=") for arg in args):
            return 0
        raise ValueError(f"jeprof printed no total for {dump}:\n{output}")
    return int(match.group(1))


def heap(binary, directory, connections=None):
    """Report retained bytes at each snapshot and allocation churn across the steady window.

    With CONNECTIONS, the count an idle workload held, also report what each one retained.
    """
    times = dict(line.split("\t") for line in (directory / "snapshots.tsv").read_text().splitlines())
    if missing := [label for label in SNAPSHOTS if label not in times]:
        raise ValueError(f"missing heap snapshots: {', '.join(missing)}")
    dump = {label: directory / f"{label}.heap" for label in SNAPSHOTS}
    seconds = (int(times["steady-end"]) - int(times["steady-start"])) / 1e9
    base = f"--base={dump['steady-start']}"
    churn = collapsed(binary, dump["steady-end"], "--alloc_space", base)
    grown = f"--base={dump['before']}"
    growth = collapsed(binary, dump["steady-end"], "--inuse_space", grown) if connections else None
    # An idle relay may allocate nothing in the window; what its connections hold must still resolve.
    if not RESOLVED.search(churn if growth is None else growth):
        raise ValueError(
            "no allocation stack has resolved MoQ frames; build with the profiling profile and frame pointers"
        )
    (directory / "churn.folded").write_text(churn)
    (directory / "retained.folded").write_text(collapsed(binary, dump["steady-end"], "--inuse_space"))
    # What the load left behind once its sessions closed: a leak candidate when it grows.
    (directory / "teardown.folded").write_text(collapsed(binary, dump["teardown"], "--inuse_space", grown))
    result = {
        "version": 1,
        "window_s": seconds,
        "retained_bytes": {label: total(binary, dump[label], "--inuse_space") for label in SNAPSHOTS},
        "churn_bytes_per_s": total(binary, dump["steady-end"], "--alloc_space", base) / seconds,
        "churn_allocs_per_s": total(binary, dump["steady-end"], "--alloc_objects", base) / seconds,
        "scope": "jemalloc's sampled estimate (lg_prof_sample); churn spans the steady window",
    }
    if growth is not None:
        (directory / "growth.folded").write_text(growth)
        result["connections"] = connections
        result["heap_bytes_per_connection"] = (
            result["retained_bytes"]["steady-end"] - result["retained_bytes"]["before"]
        ) / connections
    (directory / "heap.json").write_text(json.dumps(result, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    check = commands.add_parser("check", help="refuse a capture this host cannot take")
    check.add_argument("mode", choices=["lock", "cpu", "heap", "instructions"])
    for name, help in [
        ("lock", "record worker off-CPU stacks of PID into DIRECTORY"),
        ("cpu", "sample CPU stacks of every PID thread into DIRECTORY"),
    ]:
        capture = commands.add_parser(name, help=help)
        capture.add_argument("pid", type=int)
        capture.add_argument("directory", type=Path)
        capture.add_argument("--delay", type=float, default=0)
        capture.add_argument("--duration", type=float, required=True)
    dumps = commands.add_parser(
        "snapshot", help="dump the heap of PID, started with prof_prefix DIRECTORY/jeprof, per label"
    )
    dumps.add_argument("pid", type=int)
    dumps.add_argument("directory", type=Path)
    dumps.add_argument("labels", nargs="+", choices=SNAPSHOTS)
    dumps.add_argument("--delay", type=float, default=0)
    dumps.add_argument("--interval", type=float, default=0)
    dumps.add_argument("--settled", help="the relay's /sessions URL, to wait until it holds no session")
    baseline = commands.add_parser("baseline", help="record the RSS of PID in DIRECTORY before an idle workload dials")
    baseline.add_argument("pid", type=int)
    baseline.add_argument("directory", type=Path)
    hold = commands.add_parser("idle", help="measure PID against its baseline once its connections settle")
    hold.add_argument("pid", type=int)
    hold.add_argument("directory", type=Path)
    hold.add_argument("stats", type=Path, help="the generator's --output")
    hold.add_argument("sessions", help="the relay's /sessions URL, which counts the connections it holds")
    hold.add_argument("--heap", type=Path, help="also dump the steady heap snapshots here")
    report = commands.add_parser("heap", help="report the snapshots in DIRECTORY against BINARY")
    report.add_argument("binary", type=Path)
    report.add_argument("directory", type=Path)
    report.add_argument("--idle", type=Path, help="the idle.json holding the connection count to divide by")
    args = parser.parse_args()
    try:
        if args.command == "check":
            require(args.mode)
        elif args.command == "lock":
            lock(args.pid, args.delay, args.duration, args.directory)
        elif args.command == "cpu":
            cpu(args.pid, args.delay, args.duration, args.directory)
        elif args.command == "snapshot":
            snapshot(args.pid, args.directory, args.labels, args.delay, args.interval, args.settled)
        elif args.command == "baseline":
            rss = {"rss_bytes": {"before": resident(args.pid)}}
            (args.directory / "idle.json").write_text(json.dumps(rss) + "\n")
        elif args.command == "idle":
            idle(args.pid, args.directory, args.stats, args.sessions, args.heap)
        else:
            heap(args.binary, args.directory, json.loads(args.idle.read_text())["connections"] if args.idle else None)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"profile: {error}\n")


if __name__ == "__main__":
    main()
