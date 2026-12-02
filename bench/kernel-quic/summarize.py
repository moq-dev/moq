"""Summarizes a kernel QUIC vs kuic results directory as Markdown tables, plus summary.json."""

import csv
import json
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


def main() -> None:
    results = Path(sys.argv[1])
    cases = {}
    references = {}
    for dir in sorted(p for p in results.iterdir() if p.is_dir()):
        if dir.name.startswith("ref-"):
            references[dir.name] = (dir / "client.log").read_text()
            continue
        meta = json.loads((dir / "meta.json").read_text())
        client = read_csv(dir / "client.csv")
        server = read_csv(dir / "server.csv")
        kind = bulk if meta["name"].startswith("bulk-") else media
        cases[meta["name"]] = {"meta": meta, **kind(meta, client, server)}

    print("## Bulk (one stream, 64 KiB writes, 10 s, clean veth)\n")
    print("| case | Gbit/s | VM CPU-s | CPU-s per GB |")
    print("| --- | ---: | ---: | ---: |")
    for name, c in cases.items():
        if name.startswith("bulk-"):
            print(f"| {name} | {c['gbps']:.2f} | {c['cpu_seconds']:.1f} | {c['cpu_seconds_per_gb']:.2f} |")

    for name, log in references.items():
        line = next((ln for ln in log.splitlines() if ln.startswith("Throughput:")), None)
        if line is None:
            raise SystemExit(f"{name}: no throughput in its log")
        print(f"| {name} (lxin perf_test, Reno) | {line.split(':', 1)[1].strip()} | - | - |")

    print("\n## Media (4 Mbit/s, 30 fps, 1 s groups; bottleneck 6 → 2 → 6 Mbit/s, 40 ms RTT, deep queue)\n")
    header = "| case | phase | delivered | ≤150 ms | ≤500 ms | ≤1 s | p50 ms | p95 ms | max ms |"
    print(header)
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for name, c in cases.items():
        if name.startswith("bulk-"):
            continue
        for phase, s in [("all", c["all"]), *c["phases"].items()]:
            print(
                f"| {name} | {phase} | {fmt(s['delivered'], '.1%')} | {fmt(s['on_time_150ms'], '.1%')}"
                f" | {fmt(s['on_time_500ms'], '.1%')} | {fmt(s['on_time_1000ms'], '.1%')}"
                f" | {fmt(s['p50_ms'], '.0f')} | {fmt(s['p95_ms'], '.0f')} | {fmt(s['max_ms'], '.0f')} |"
            )

    (results.parent / "summary.json").write_text(json.dumps(cases, indent=1))


if __name__ == "__main__":
    main()
