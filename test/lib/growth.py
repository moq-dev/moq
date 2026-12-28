"""Sample process resources and judge whether they keep growing.

Two subcommands, so a harness samples while its workload runs and judges once it ends:

    growth.py sample --out samples.jsonl --interval 5 --seconds 600 relay=<pid>=<log> ...
    growth.py judge samples.jsonl --warmup 60 --max allocated=400 --max rss=4000

`sample` waits for each process to log that its SIGUSR1 handler is up, then on each tick reads
its resident set (VmRSS), descriptor count and I/O counters from /proc, sends it SIGUSR1, and waits for the
`jemalloc heap allocated=N resident=N tasks=N` line that `moq_tokio::jemalloc` logs in answer, so every
sample pairs with the exact live heap at that moment. A process that exits, or never answers,
fails the run: a gap is not a flat line. `--rss-only` samples processes on the system allocator,
which have no heap to report, for their resident set and counters alone.

`judge` fits each process's slope after warm-up with the Theil-Sen estimator, the median of the
slopes between every pair of samples, which in-flight data swinging between samples (cached
groups, receive buffers) moves far less than a least-squares fit. For io_uring, it removes the
bounded UDP buffer allocations from the live heap before fitting. It fails naming the process
and measure whose slope exceeds its limit in bytes per second. Descriptor and task counts churn
in a bounded band instead, so they fail only when the later half's floor rises above the earlier
half's ceiling by more than their limit, in counts.
"""

import argparse
import json
import os
import re
import signal
import statistics
import sys
import time
from pathlib import Path

ANSI = re.compile(r"\x1b\[[0-9;]*m")
# Logged once the SIGUSR1 handler is registered: a signal before it would kill the process.
READY = "jemalloc heap profiling"
# How long a process may take to start answering SIGUSR1.
READY_SECONDS = 30
# The steady harness also accepts older binary overrides without task counts or pools.
HEAP = re.compile(
    r"jemalloc heap allocated=(\d+) resident=(\d+)(?: tasks=(\d+))?(?: worker_tasks=(\d+))?"
    r"(?: pool_bytes=(\d+))?(?: pool_allocated=(\d+))?(?: pool_limit=(\d+))?"
)
POOL_FIELDS = ("pool_bytes", "pool_allocated", "pool_limit")
# How long a process may take to log its heap after SIGUSR1; it answers on its runtime, so a
# busy process takes milliseconds.
ANSWER_SECONDS = 10


def heap_lines(text):
    """Heap bytes, runtime task counts and any UDP pools from each complete report."""
    fields = ("allocated", "resident", "tasks", "worker_tasks", *POOL_FIELDS)
    return [{key: int(v) for key, v in zip(fields, row) if v} for row in HEAP.findall(ANSI.sub("", text))]


def proc_fields(path):
    """The `name: value` fields of a /proc file, as a dict of strings."""
    fields = {}
    for line in Path(path).read_text().splitlines():
        name, _, value = line.partition(":")
        fields[name.strip()] = value.strip()
    return fields


class Process:
    def __init__(self, spec, heap=True):
        try:
            self.label, pid, log = spec.split("=", 2)
            self.pid = int(pid)
        except ValueError:
            raise SystemExit(f"error: expected label=pid=log, got {spec!r}")
        self.log = Path(log)
        # Without a jemalloc heap to ask for, a sample is the resident set and counters alone.
        self.heap = heap
        self.offset = 0
        self.pending = ""

    def _read_lines(self):
        """Read only complete lines appended to the log since the last poll."""
        try:
            with self.log.open("rb") as f:
                f.seek(self.offset)
                chunk = f.read()
                self.offset += len(chunk)
        except FileNotFoundError:
            return ""
        if not chunk:
            return ""
        text = self.pending + chunk.decode("utf-8", errors="replace")
        if "\n" not in text:
            self.pending = text
            return ""
        complete, self.pending = text.rsplit("\n", 1)
        return complete + "\n"

    def wait_ready(self):
        if not self.heap:
            return
        deadline = time.monotonic() + READY_SECONDS
        while READY not in ANSI.sub("", self._read_lines()):
            if not self.alive():
                raise SystemExit(f"error: {self.label} (pid {self.pid}) exited before it answered SIGUSR1")
            if time.monotonic() > deadline:
                raise SystemExit(f"error: {self.label} never logged {READY!r}; is it built with the jemalloc feature?")
            time.sleep(0.05)

    def alive(self):
        """Whether the process still runs: an exited child of the harness lingers as a zombie
        until reaped, with its /proc entry but no memory."""
        try:
            stat = Path(f"/proc/{self.pid}/stat").read_text()
        except FileNotFoundError:
            return False
        # The state follows the command name, which may itself hold spaces or parentheses.
        return stat.rpartition(")")[2].split()[0] not in ("Z", "X")

    def sample(self):
        try:
            status = proc_fields(f"/proc/{self.pid}/status")
            fds = len(os.listdir(f"/proc/{self.pid}/fd"))
            io = proc_fields(f"/proc/{self.pid}/io")
        except FileNotFoundError:
            status = {}
        if not self.alive() or "VmRSS" not in status:
            raise SystemExit(f"error: {self.label} (pid {self.pid}) exited while being sampled")
        # VmRSS reads `1234 kB`.
        rss = int(status["VmRSS"].split()[0]) * 1024
        counters = {"label": self.label, "rss": rss, "fds": fds, "rchar": int(io["rchar"]), "wchar": int(io["wchar"])}
        if not self.heap:
            return counters
        # Drain any non-heap log output written since the previous sample before signalling.
        if heap_lines(self._read_lines()):
            raise SystemExit(f"error: {self.label} logged an unsolicited jemalloc heap report before SIGUSR1")
        os.kill(self.pid, signal.SIGUSR1)
        deadline = time.monotonic() + ANSWER_SECONDS
        answers = []
        while not answers:
            answers = heap_lines(self._read_lines())
            if answers:
                break
            if time.monotonic() > deadline:
                raise SystemExit(
                    f"error: {self.label} logged no jemalloc heap within {ANSWER_SECONDS}s of SIGUSR1; "
                    "is it built with the jemalloc feature?"
                )
            time.sleep(0.02)
        if len(answers) != 1:
            raise SystemExit(f"error: {self.label} answered {len(answers)} heap reports to one SIGUSR1")
        return {**counters, **answers[0]}


def sample(args):
    processes = [Process(spec, heap=not args.rss_only) for spec in args.process]
    for process in processes:
        process.wait_ready()
    start = time.monotonic()
    with open(args.out, "w") as out:
        tick = 0
        while True:
            t = time.monotonic() - start
            for process in processes:
                record = process.sample()
                record["t"] = round(t, 3)
                out.write(json.dumps(record) + "\n")
            out.flush()
            tick += 1
            if tick * args.interval > args.seconds:
                return 0
            time.sleep(max(0.0, start + tick * args.interval - time.monotonic()))


def theil_sen(points):
    """The median slope between every pair of points with distinct times."""
    slopes = [(y2 - y1) / (t2 - t1) for i, (t1, y1) in enumerate(points) for t2, y2 in points[i + 1 :] if t2 != t1]
    if not slopes:
        raise ValueError("a slope needs two samples at distinct times")
    return statistics.median(slopes)


COUNTS = {"tasks", "worker_tasks", "fds"}


def rise(points):
    """How far the later half's floor sits above the earlier half's ceiling.

    Bounded churn, spikes and declines stay at or under zero; a leak keeps lifting the floor."""
    values = [value for _, value in points]
    half = len(values) // 2
    return min(values[half:]) - max(values[:half])


def human(rate):
    """A signed byte rate per second, as a short string."""
    for unit in ("B", "KiB", "MiB"):
        if abs(rate) < 1024 or unit == "MiB":
            return f"{rate:+.1f} {unit}/s"
        rate /= 1024


def check_pools(label, records, after, entry, failures):
    """Check the absolute ceiling even during warm-up, before discounting any buffers."""
    if not any(field in r for r in records for field in POOL_FIELDS):
        return
    for field in (*POOL_FIELDS, "allocated"):
        if any(field not in r for r in records):
            raise SystemExit(f"error: {label} missing {field} samples")
    limit = records[0]["pool_limit"]
    for r in records:
        if r["pool_limit"] != limit or not 0 <= r["pool_bytes"] <= r["pool_allocated"] <= r["allocated"]:
            raise SystemExit(f"error: {label} inconsistent pool accounting at {r['t']}s")
    peak = max(r["pool_allocated"] for r in records)
    if peak > limit:
        failures.append(f"{label} pool_allocated peaked at {peak} bytes, over its {limit} byte limit")
    for field in ("pool_bytes", "pool_allocated"):
        entry[field] = {"first": after[0][field], "last": after[-1][field]}
    entry["pool_allocated"].update(peak=peak, limit=limit)


def judge(args):
    limits = {}
    for spec in args.max:
        measure, _, limit = spec.partition("=")
        try:
            limits[measure] = float(limit)
        except ValueError:
            raise SystemExit(f"error: expected measure=units-per-second, got {spec!r}")
    flows = {}
    for spec in args.flow:
        label, _, counter = spec.partition("=")
        if counter not in ("rchar", "wchar"):
            raise SystemExit(f"error: expected label=rchar or label=wchar, got {spec!r}")
        flows[label] = counter

    series = {}
    for line in Path(args.samples).read_text().splitlines():
        record = json.loads(line)
        series.setdefault(record["label"], []).append(record)
    if not series:
        raise SystemExit("error: no samples")

    report = {"warmup": args.warmup, "limits": limits, "processes": {}}
    failures = []
    for label, records in series.items():
        after = [r for r in records if r["t"] >= args.warmup]
        if len(after) < args.min_samples:
            raise SystemExit(
                f"error: {label} has {len(after)} samples after the {args.warmup}s warm-up; "
                f"a slope needs at least {args.min_samples}"
            )
        span = after[-1]["t"] - after[0]["t"]
        entry = {"samples": len(after), "seconds": span}
        if "allocated" in limits:
            check_pools(label, records, after, entry, failures)
        for measure, limit in limits.items():
            if any(measure not in r for r in after):
                raise SystemExit(f"error: {label} missing {measure} samples after warm-up")
            if measure == "allocated":
                points = [(r["t"], r["allocated"] - r.get("pool_allocated", 0)) for r in after]
            else:
                points = [(r["t"], r[measure]) for r in after]
            slope = theil_sen(points)
            entry[measure] = {"slope": slope, "first": points[0][1], "last": points[-1][1]}
            if measure in COUNTS:
                growth = entry[measure]["rise"] = rise(points)
                rate, bound = f"{growth:+g} rise", f"{limit:+g}"
            else:
                growth = slope
                rate, bound = human(slope), human(limit)
            verdict = "ok"
            if growth > limit:
                verdict = "GROWING"
                failures.append(f"{label} {measure} grew {rate}, over its {bound} limit")
            first, last = points[0][1], points[-1][1]
            span_text = f"{first} -> {last}" if measure in COUNTS else f"{first / 2**20:.1f} -> {last / 2**20:.1f} MiB"
            print(f"{label:>8} {measure:>9}: {rate:>14} (limit {bound}), {span_text}  {verdict}")
        # A process that stops moving data is idle, and an idle process has nothing to leak: every
        # interval after warm-up must move media, so a stall late in the run fails as one at its start.
        if label in flows:
            counter = flows[label]
            entry[counter] = after[-1][counter] - after[0][counter]
            rates = [(b[counter] - a[counter]) / (b["t"] - a["t"]) for a, b in zip(after, after[1:]) if b["t"] > a["t"]]
            slowest = min(rates, default=0)
            print(f"{label:>8} {counter:>9}: {slowest / 1024:.1f} KiB/s in its slowest interval after warm-up")
            if slowest < args.min_flow:
                failures.append(
                    f"{label} moved {slowest:.0f} B/s in an interval after warm-up, under {args.min_flow:.0f} B/s: "
                    "the chain stalled"
                )
        report["processes"][label] = entry
    for label in flows:
        if label not in series:
            failures.append(f"{label} was never sampled")

    report["failures"] = failures
    if args.report:
        Path(args.report).write_text(json.dumps(report, indent=2) + "\n")
    for failure in failures:
        print(f"error: {failure}", file=sys.stderr)
    return 1 if failures else 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)

    s = commands.add_parser("sample", help="sample processes' memory until the time is up")
    s.add_argument("--out", required=True, help="JSON lines to write, one per process per tick")
    s.add_argument("--interval", type=float, default=5, help="seconds between ticks")
    s.add_argument("--seconds", type=float, required=True, help="how long to sample")
    s.add_argument(
        "--rss-only", action="store_true", help="sample VmRSS and counters alone, of processes built without jemalloc"
    )
    s.add_argument("process", nargs="+", help="label=pid=log, the log the process writes its heap reports to")

    j = commands.add_parser("judge", help="fail on a slope after warm-up")
    j.add_argument("samples", help="what `sample` wrote")
    j.add_argument("--warmup", type=float, default=0, help="seconds of samples to ignore")
    j.add_argument(
        "--max",
        action="append",
        default=[],
        required=True,
        help="measure=limit: bytes/s for rss, allocated or resident; a count rise for tasks, worker_tasks or fds",
    )
    j.add_argument("--flow", action="append", default=[], help="label=rchar|wchar, a counter that must keep moving")
    j.add_argument(
        "--min-flow", type=float, default=1024, help="bytes per second each --flow must move in every interval"
    )
    j.add_argument("--min-samples", type=int, default=10, help="samples each process needs after warm-up")
    j.add_argument("--report", help="JSON summary to write")

    args = parser.parse_args(argv)
    return sample(args) if args.command == "sample" else judge(args)


if __name__ == "__main__":
    sys.exit(main())
