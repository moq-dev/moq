"""Summarizes a kernel QUIC vs kuic results directory as Markdown tables, plus summary.json."""

import csv
import json
import statistics
import sys
from pathlib import Path

# Media phases, by capture time: the bottleneck runs 6, then 2, then 6 Mbit/s.
PHASES = [("6 Mbit/s", 0, 10), ("2 Mbit/s", 10, 20), ("recovery", 20, 30)]
DEADLINES_MS = [150, 500, 1000]


def read_csv(path: Path) -> list[dict[str, int]]:
    with path.open() as f:
        return [{k: int(v) for k, v in row.items()} for row in csv.DictReader(f)]


def percentile(values: list[float], p: float) -> float | None:
    if not values:
        return None
    values = sorted(values)
    return values[min(len(values) - 1, int(p / 100 * len(values)))]


def cpu_seconds(meta: dict) -> float:
    return meta["cpu_busy_jiffies"] / meta["hz"]


def packet_size(dir: Path) -> float:
    """The sender veth's average transmitted packet, in bytes, over the case."""
    before, after = (
        json.loads((dir / f"snd-link-{when}.json").read_text())[0]["stats64"]["tx"] for when in ("before", "after")
    )
    return (after["bytes"] - before["bytes"]) / (after["packets"] - before["packets"])


def bulk(meta: dict, client: list[dict], server: list[dict]) -> dict:
    if not server:
        raise SystemExit(f"{meta['name']}: the server received nothing")
    start = min(r["capture_ns"] for r in client)
    end = max(r["recv_ns"] for r in server)
    received = sum(r["size"] for r in server)
    cpu = cpu_seconds(meta)
    return {
        "gbps": received * 8 / (end - start),
        "received_bytes": received,
        "cpu_seconds": cpu,
        "cpu_seconds_per_gb": cpu / (received / 1e9),
    }


def media(meta: dict, client: list[dict], server: list[dict]) -> dict:
    received = {(r["group"], r["frame"]): r["recv_ns"] for r in server}
    start = min(r["capture_ns"] for r in client)
    frames = []
    for r in client:
        recv = received.get((r["group"], r["frame"]))
        latency = None if recv is None else (recv - r["capture_ns"]) / 1e6
        frames.append(((r["capture_ns"] - start) / 1e9, latency))

    def stats(rows: list[tuple[float, float | None]]) -> dict:
        latencies = [lat for _, lat in rows if lat is not None]
        out = {
            "frames": len(rows),
            "delivered": len(latencies) / len(rows) if rows else None,
            "p50_ms": percentile(latencies, 50),
            "p95_ms": percentile(latencies, 95),
            "p99_ms": percentile(latencies, 99),
            "max_ms": max(latencies, default=None),
        }
        for d in DEADLINES_MS:
            on_time = sum(1 for lat in latencies if lat <= d)
            out[f"on_time_{d}ms"] = on_time / len(rows) if rows else None
        return out

    return {
        "all": stats(frames),
        "phases": {name: stats([f for f in frames if lo <= f[0] < hi]) for name, lo, hi in PHASES},
        "timeline": frames,
        "cpu_seconds": cpu_seconds(meta),
    }


def fmt(v: float | None, spec: str) -> str:
    return "-" if v is None else format(v, spec)


def spread(values: list[float | None], spec: str) -> str:
    """The median across repetitions, with the range when there is more than one."""
    values = sorted(v for v in values if v is not None)
    if not values:
        return "-"
    median = statistics.median(values)
    if len(values) == 1:
        return format(median, spec)
    return f"{format(median, spec)} ({format(values[0], spec)}–{format(values[-1], spec)})"


def reference_gbps(name: str, log: str) -> float:
    line = next((ln for ln in log.splitlines() if ln.startswith("Throughput:") and ln.split(":", 1)[1].strip()), None)
    if line is None:
        raise SystemExit(f"{name}: no throughput in its log")
    value, unit = line.split(":", 1)[1].split()[:2]
    scale = {"Gbits/sec": 1, "Mbits/sec": 1e-3, "Kbits/sec": 1e-6}
    if unit not in scale:
        raise SystemExit(f"{name}: unknown throughput unit {unit!r}")
    return float(value) * scale[unit]


def main() -> None:
    results = Path(sys.argv[1])
    cases: dict[str, list[dict]] = {}
    references: dict[str, list[float]] = {}
    profiles: list[Path] = []
    for case in sorted(p for p in results.iterdir() if p.is_dir()):
        for rep in sorted(p for p in case.iterdir() if p.is_dir()):
            if case.name.startswith("ref-"):
                references.setdefault(case.name, []).append(reference_gbps(case.name, (rep / "client.log").read_text()))
                continue
            if case.name.startswith("profile-"):
                profiles.append(rep / "profile.txt")
            meta = json.loads((rep / "meta.json").read_text())
            client = read_csv(rep / "client.csv")
            server = read_csv(rep / "server.csv")
            kind = media if meta["name"].startswith("media-") else bulk
            run = {"meta": meta, "packet_bytes": packet_size(rep), **kind(meta, client, server)}
            cases.setdefault(case.name, []).append(run)

    reps = max((len(r) for r in cases.values()), default=0)
    print(f"Each cell is the median of {reps} runs, with the range in parentheses.\n")
    print("## Bulk (one stream, 64 KiB writes, 10 s, clean veth)\n")
    print("| case | Gbit/s | CPU-s per GB | bytes per packet |")
    print("| --- | ---: | ---: | ---: |")
    for name, runs in cases.items():
        if name.startswith("bulk-"):
            gbps = spread([r["gbps"] for r in runs], ".2f")
            cpu = spread([r["cpu_seconds_per_gb"] for r in runs], ".1f")
            packet = spread([r["packet_bytes"] for r in runs], ".0f")
            print(f"| {name} | {gbps} | {cpu} | {packet} |")
    for name, runs in references.items():
        print(f"| {name} (lxin perf_test, Reno, 4 KiB writes) | {spread(runs, '.2f')} | - | - |")

    print("\n## Media (4 Mbit/s, 30 fps, 1 s groups; bottleneck 6 → 2 → 6 Mbit/s, 40 ms RTT, deep queue)\n")
    print("| case | phase | delivered | ≤150 ms | ≤500 ms | p50 ms | p95 ms |")
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: |")
    for name, runs in cases.items():
        if not name.startswith("media-"):
            continue
        for phase in ["all", *(p for p, _, _ in PHASES)]:
            stats = [r["all"] if phase == "all" else r["phases"][phase] for r in runs]
            print(
                f"| {name} | {phase} | {spread([s['delivered'] for s in stats], '.0%')}"
                f" | {spread([s['on_time_150ms'] for s in stats], '.0%')}"
                f" | {spread([s['on_time_500ms'] for s in stats], '.0%')}"
                f" | {spread([s['p50_ms'] for s in stats], '.0f')} | {spread([s['p95_ms'] for s in stats], '.0f')} |"
            )

    if profiles:
        print("\n## Profiles (perf, every CPU, self time by binary and symbol)\n")
        for path in profiles:
            print(f"- {path.relative_to(results)}")

    (results.parent / "summary.json").write_text(json.dumps(cases, indent=1))


if __name__ == "__main__":
    main()
