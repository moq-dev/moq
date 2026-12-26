#!/usr/bin/env python3
"""Count relay instructions and sample their callers on disjoint pinned cores."""

import argparse
import bisect
import json
import math
import os
import profile as profiles
import resource
import signal
import struct
import subprocess
import time
from pathlib import Path


def cpus(value):
    if not value:
        raise ValueError("pinning requires BENCH_RELAY_CPUS and BENCH_GENERATOR_CPUS")
    result = set()
    for part in value.split(","):
        first, _, last = part.partition("-")
        first, last = int(first), int(last or first)
        if first < 0 or last < first:
            raise ValueError(f"invalid CPU range: {part}")
        result.update(range(first, last + 1))
    return result


def affinity(workers):
    """The disjoint relay and generator CPU sets, with a relay CPU per worker."""
    relay = cpus(os.environ.get("BENCH_RELAY_CPUS", ""))
    generator = cpus(os.environ.get("BENCH_GENERATOR_CPUS", ""))
    allowed = os.sched_getaffinity(0)
    if relay & generator or not (relay | generator) <= allowed:
        raise ValueError("relay and generator CPU sets must be disjoint subsets of the allowed CPUs")
    if len(relay) < max(map(int, workers.split())):
        raise ValueError("relay CPU set has fewer CPUs than workers")
    # A hybrid event silently counts nothing when its task runs on the other core type.
    core = Path("/sys/devices/cpu_core/cpus")
    if core.exists() and not (relay | generator) <= cpus(core.read_text().strip()):
        raise ValueError("pinning requires performance cores on a hybrid CPU")
    return relay, generator


def settings(workers):
    relay, generator = affinity(workers)
    period = int(os.environ.get("BENCH_INSTRUCTION_PERIOD", "1000003"))
    if period <= 0:
        raise ValueError("BENCH_INSTRUCTION_PERIOD must be positive")
    return dict(relay_cpus=sorted(relay), generator_cpus=sorted(generator), period=period)


def events():
    prefix = "cpu_core/" if Path("/sys/devices/cpu_core").exists() else ""
    return [f"{prefix}{name}{'/' if prefix else ''}" for name in ("instructions", "cycles")]


def mmap_pages(mlock_kb, memlock, cpus, page_size):
    # perf record -p shares a ring per online CPU across the target threads.
    # Each needs a metadata page plus a power of two data pages.
    if memlock == resource.RLIM_INFINITY:
        return 64
    # The kernel rounds each allowance to pages before applying the CPU share.
    mlock_pages = mlock_kb * 1024 // page_size
    memlock_pages = memlock // page_size // cpus
    available = mlock_pages + memlock_pages - 1
    if available < 1:
        raise ValueError("insufficient locked memory for perf buffers; raise ulimit -l or perf_event_mlock_kb")
    return min(64, 1 << (available.bit_length() - 1))


def commands(config, counters):
    pages = mmap_pages(
        int(Path("/proc/sys/kernel/perf_event_mlock_kb").read_text()),
        resource.getrlimit(resource.RLIMIT_MEMLOCK)[0],
        os.sysconf("SC_NPROCESSORS_ONLN"),
        os.sysconf("SC_PAGE_SIZE"),
    )
    stat = ["perf", "stat", "-j", "-e", ",".join([*counters, "task-clock"])]
    record = [
        "perf",
        "record",
        "--quiet",
        "--no-buildid-cache",
        "-m",
        str(pages),
        "-e",
        counters[0],
        "-c",
        str(config["period"]),
        "--call-graph",
        "fp",
        "-k",
        "monotonic",
    ]
    return stat, record


def counter_values(stats, events):
    counts = {}
    for event in [*events, "task-clock"]:
        matches = [row for row in stats if row["event"] == event]
        if len(matches) != 1:
            raise ValueError(f"missing or duplicate perf counter: {event}")
        row = matches[0]
        try:
            value = float(row["counter-value"])
        except ValueError as error:
            raise ValueError(f"perf cannot count {event}: {row['counter-value']}") from error
        if not math.isfinite(value) or value <= 0 or float(row["pcnt-running"]) != 100:
            raise ValueError(f"invalid or multiplexed perf counter: {event}")
        counts[event] = value
    return counts


def stat_rows(text):
    return [json.loads(line.rstrip(",")) for line in text.splitlines() if line.strip().startswith("{")]


def probe(workers):
    config = settings(workers)
    counters = events()
    stat, record = commands(config, counters)
    # Exercise the same per-process mmap layout as the relay without waiting for samples.
    try:
        result = subprocess.run(
            [*stat, "--", "true"], check=True, stderr=subprocess.PIPE, text=True, env=dict(os.environ, LC_ALL="C")
        )
        counter_values(stat_rows(result.stderr), counters)
        subprocess.run([*record, "-p", str(os.getpid()), "-o", os.devnull, "--", "true"], check=True)
    except subprocess.CalledProcessError as error:
        raise ValueError(
            f"perf {error.cmd[1]} probe failed; check kernel event access, hardware counters and ulimit -l. "
            f"{error.stderr or ''}"
        ) from error


class Controlled:
    """An acknowledged perf control channel bounds the actual counter window."""

    def __init__(self, command, log):
        self.record = command[1] == "record"
        read, self.write = os.pipe()
        self.read, write = os.pipe()
        try:
            self.process = subprocess.Popen(
                [*command, "--delay", "-1", "--control", f"fd:{read},{write}"],
                pass_fds=(read, write),
                stdout=log,
                stderr=log,
                env=dict(os.environ, LC_ALL="C", DEBUGINFOD_URLS=""),
            )
        finally:
            os.close(read)
            os.close(write)

    def command(self, command):
        before = time.time_ns()
        os.write(self.write, command.encode() + b"\n")
        ack = b""
        while not ack.endswith(b"\0"):
            if not (part := os.read(self.read, 1)):
                raise ValueError(f"perf exited before acknowledging {command}; see perf.log")
            ack += part
        after = time.time_ns()
        if ack != b"ack\n\0":
            raise ValueError(f"unexpected perf acknowledgement: {ack!r}")
        return [before / 1e6, after / 1e6]

    def close(self):
        try:
            if self.process.poll() is None:
                if self.record:
                    # Record must finish its header before exiting; stat exits on SIGINT.
                    self.command("stop")
                else:
                    self.process.send_signal(signal.SIGINT)
        except (OSError, ValueError):
            self.process.kill()
            raise
        finally:
            os.close(self.write)
            os.close(self.read)
            self.process.wait()
        status = self.process.wait()
        if status != 0 and (self.record or status != -signal.SIGINT):
            raise ValueError(f"perf failed ({status}); see perf.log")


def capture(pid, directory, delay, duration):
    if not math.isfinite(delay) or delay < 0 or not math.isfinite(duration) or duration <= 0:
        raise ValueError("capture needs a nonnegative delay and a positive duration")
    config = settings("1")
    for task in (Path("/proc") / str(pid) / "task").iterdir():
        if os.sched_getaffinity(int(task.name)) != set(config["relay_cpus"]):
            raise ValueError(f"relay thread {task.name} has unexpected affinity")
    directory.mkdir(parents=True, exist_ok=True)
    counters = events()
    names = profiles.threads(pid)
    running = []
    try:
        with (directory / "perf.log").open("w") as log:
            stat_args, record_args = commands(config, counters)
            stat = Controlled([*stat_args, "-p", str(pid), "-o", str(directory / "stat.json")], log)
            running.append(stat)
            record = Controlled([*record_args, "-p", str(pid), "-o", str(directory / "perf.data")], log)
            running.append(record)
            # These also prove both processes have attached before the warmup starts.
            stat.command("disable")
            record.command("disable")
            time.sleep(delay)
            # Sampling interrupts run as the relay's kernel instructions, and their cost
            # follows its stack depth, so the stacks come from the next window instead.
            start = stat.command("enable")
            load = [host_load()]
            time.sleep(duration)
            end = stat.command("disable")
            load.append(host_load())
            record.command("enable")
            time.sleep(duration)
            record.command("disable")
    finally:
        errors = []
        for process in reversed(running):
            try:
                process.close()
            except (OSError, ValueError) as error:
                errors.append(str(error))
        if errors:
            raise ValueError("; ".join(errors))
    names.update(profiles.threads(pid))
    (directory / "window.json").write_text(
        json.dumps(
            dict(
                **config,
                start_ms=start,
                end_ms=end,
                threads=names,
                events=counters,
                sample_rate_limit=int(Path("/proc/sys/kernel/perf_event_max_sample_rate").read_text()),
                host_load_1m=load,
            ),
            indent=2,
        )
        + "\n"
    )


def host_load():
    """Other host work can change after admission, so each window keeps the load it ran under."""
    return float(Path("/proc/loadavg").read_text().split()[0])


def delivered(rows, at):
    """Interpolate delivery, never extrapolate past the generator's reports."""
    index = bisect.bisect_left([row["timestamp_ms"] for row in rows], at)
    if index == len(rows) or at < rows[0]["timestamp_ms"]:
        raise ValueError("generator reports do not bracket the counter window")
    if rows[index]["timestamp_ms"] == at:
        return rows[index]["frames_recv"]
    first, last = rows[index - 1], rows[index]
    weight = (at - first["timestamp_ms"]) / (last["timestamp_ms"] - first["timestamp_ms"])
    return first["frames_recv"] + weight * (last["frames_recv"] - first["frames_recv"])


def reduce(window, stats, rows):
    if len(rows) < 2:
        raise ValueError("fewer than two generator reports")
    for row in rows:
        for key in ("timestamp_ms", "frames_recv"):
            if not isinstance(row[key], (int, float)) or not math.isfinite(row[key]) or row[key] < 0:
                raise ValueError(f"invalid generator counter: {key}")
    for first, last in zip(rows, rows[1:]):
        if last["timestamp_ms"] < first["timestamp_ms"] or last["frames_recv"] < first["frames_recv"]:
            raise ValueError("generator counters moved backwards")
        # Catch-up ticks can observe the same cumulative snapshot at millisecond
        # resolution. Different counters at that timestamp cannot be interpolated.
        if last["timestamp_ms"] == first["timestamp_ms"] and last["frames_recv"] != first["frames_recv"]:
            raise ValueError("conflicting generator counters at the same timestamp")
    start, end = [sum(window[key]) / 2 for key in ("start_ms", "end_ms")]
    if end <= start:
        raise ValueError("counter window did not advance")
    frames = delivered(rows, end) - delivered(rows, start)
    if frames <= 0:
        raise ValueError("no frames delivered in the counter window")
    counts = counter_values(stats, window["events"])
    return dict(
        version=1,
        **window,
        window_start_ms=start,
        window_end_ms=end,
        boundary_uncertainty_ms=[b - a for a, b in (window["start_ms"], window["end_ms"])],
        delivered_frames=frames,
        recv_fps=frames * 1000 / (end - start),
        counters=counts,
        instructions_per_frame=counts[window["events"][0]] / frames,
        cycles_per_frame=counts[window["events"][1]] / frames,
        scope="all relay threads, user and kernel; delivery interpolated at acknowledged counter boundaries",
    )


def report(directory, load, inline=False):
    validate_data(directory / "perf.data")
    window = json.loads((directory / "window.json").read_text())
    stats = stat_rows((directory / "stat.json").read_text())
    result = reduce(window, stats, [json.loads(line) for line in load.read_text().splitlines()])
    records = profiles.parse(profiles.perf_script(directory / "perf.data", inline=inline), kernel=True)
    records = [row for row in records if row[2].startswith(window["events"][0])]
    if not records or not any(profiles.RESOLVED.search(frame) for _, _, _, frames in records for frame in frames):
        raise ValueError("no instruction samples have resolved MoQ frames")
    from collections import Counter

    folded = Counter()
    for tid, _, _, frames in records:
        folded[";".join([window["threads"].get(tid, f"tid-{tid}"), *reversed(frames)])] += window["period"]
    result["instruction_samples"] = len(records)
    (directory / "instructions.folded").write_text(
        "".join(f"{stack} {count}\n" for stack, count in folded.most_common())
    )
    (directory / "instructions.json").write_text(json.dumps(result, indent=2) + "\n")


def lost(rows, start, end):
    """Groups the generator confirmed lost between the reports bracketing the window.

    A skipped group is counted once the next group it reaches finishes or fails, so the
    count can trail the window by that group's read as well as by the --max-delay wait.
    """
    before = [row for row in rows if row["timestamp_ms"] <= start]
    after = [row for row in rows if row["timestamp_ms"] >= end]
    if not before or not after:
        raise ValueError("generator reports do not bracket the counter window")
    return after[0]["groups_lost"] - before[-1]["groups_lost"]


def summarize(run, labels):
    """Print each revision's median and range across rounds at each worker count, and keep them."""
    from statistics import median

    result = {}
    for label in labels:
        configurations = {}
        for path in sorted((run / "relay" / label).glob("round-*/instructions-*/*/instructions/instructions.json")):
            # Worker counts are separate configurations, never one revision-wide range.
            workers = path.relative_to(run / "relay" / label).parts[1].removeprefix("instructions-")
            cell = json.loads(path.read_text())
            rows = [json.loads(line) for line in (path.parent.parent / "load.jsonl").read_text().splitlines()]
            configurations.setdefault(workers, dict(cells=[]))["cells"].append(
                dict(
                    cell=str(path.relative_to(run)),
                    instructions_per_frame=cell["instructions_per_frame"],
                    cycles_per_frame=cell["cycles_per_frame"],
                    recv_fps=cell["recv_fps"],
                    groups_lost=lost(rows, cell["window_start_ms"], cell["window_end_ms"]),
                    host_load_1m=max(cell.get("host_load_1m", [math.nan])),
                )
            )
        if not configurations:
            raise ValueError(f"no instruction cells for {label}")
        for configuration in configurations.values():
            cells = configuration["cells"]
            for key in ("instructions_per_frame", "cycles_per_frame", "recv_fps", "groups_lost", "host_load_1m"):
                values = [cell[key] for cell in cells]
                configuration[key] = dict(median=median(values), min=min(values), max=max(values))
        result[label] = dict(sorted(configurations.items(), key=lambda item: int(item[0])))
    (run / "instructions-summary.json").write_text(json.dumps(result, indent=2) + "\n")
    print(
        f"\n{'revision':<20} {'workers':>7} {'kinstr/frame [min-max]':>26} {'kcycles/frame':>14} "
        f"{'fps [min-max]':>24} {'lost':>6} {'load':>5}"
    )
    for label, configurations in result.items():
        for workers, row in configurations.items():
            i, c, f = row["instructions_per_frame"], row["cycles_per_frame"], row["recv_fps"]
            print(
                f"{label:<20} {workers:>7} {i['median'] / 1e3:>9.1f} [{i['min'] / 1e3:.1f}-{i['max'] / 1e3:.1f}] "
                f"{c['median'] / 1e3:>14.1f} {f['median']:>9.0f} [{f['min']:.0f}-{f['max']:.0f}] "
                f"{row['groups_lost']['max']:>6} {row['host_load_1m']['max']:>5.1f}"
            )


def validate_data(path):
    """Reject lost or throttled samples before expensive symbolization."""
    data = path.read_bytes()
    if data[:8] != b"PERFILE2" or len(data) < 56:
        raise ValueError("unsupported or incomplete perf.data header")
    offset, size = struct.unpack_from("<QQ", data, 40)
    end = offset + size
    if not size or end > len(data):
        raise ValueError("incomplete perf.data recording")
    while offset < end:
        if end - offset < 8:
            raise ValueError("incomplete perf.data record header")
        kind, _, size = struct.unpack_from("<IHH", data, offset)
        if size < 8 or offset + size > end:
            raise ValueError("invalid perf.data record")
        # perf_event_header types: LOST, THROTTLE, LOST_SAMPLES. perf script's
        # --show-lost-events omits THROTTLE, which would bias fixed-period attribution.
        if kind in (2, 5, 13):
            raise ValueError(
                f"perf lost or throttled samples (record type {kind}); inspect the host's "
                "kernel.perf_event_max_sample_rate and capture buffers before choosing a fixed period"
            )
        offset += size


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("check")
    check.add_argument("workers")
    affinity_args = sub.add_parser("affinity")
    affinity_args.add_argument("workers")
    capture_args = sub.add_parser("capture")
    capture_args.add_argument("pid", type=int)
    capture_args.add_argument("directory", type=Path)
    capture_args.add_argument("--delay", type=float, default=7)
    capture_args.add_argument("--duration", type=float, default=5)
    report_args = sub.add_parser("report")
    report_args.add_argument("directory", type=Path)
    report_args.add_argument("load", type=Path)
    report_args.add_argument("--inline", action="store_true", help="expand inline frames in the folded stacks")
    summarize_args = sub.add_parser("summarize")
    summarize_args.add_argument("run", type=Path)
    summarize_args.add_argument("labels", nargs="+")
    args = parser.parse_args()
    try:
        if args.command == "check":
            probe(args.workers)
        elif args.command == "affinity":
            affinity(args.workers)
        elif args.command == "capture":
            capture(args.pid, args.directory, args.delay, args.duration)
        elif args.command == "summarize":
            summarize(args.run, args.labels)
        else:
            report(args.directory, args.load, args.inline)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"instructions: {error}\n")


if __name__ == "__main__":
    main()
