"""Sample both relays' cache pools during a mixed-cache run, then report and judge it.

    analyze.py sample --out metrics.jsonl --seconds 60 origin=<metrics url> edge=<metrics url>
    analyze.py report <run dir> --warmup 15 --out report.json

`sample` scrapes each relay's `/metrics` once a second for the cache gauges and media byte
totals. `report` reads, per scenario directory, the bench JSONL lines, the bench processes'
`moq_bench::arrivals` debug lines, and the relays' `moq_net::cache` debug events, attributing
each relay session to its bench process by the UDP port `roles.json` reserved for it. It
prints one report per scenario and fails when:

- a relay's `/metrics` samples are missing;
- a bench process never established every subscription, or one dropped while measuring;
- a viewer, joiner, or bulk reader lost a group, or gave up or failed one before its first frame;
- a joiner never saw a frame, or its first frame took longer than the two-second group it joined;
- the joiners' first groups do not match the first group the edge served each joiner session.
"""

import argparse
import json
import re
import statistics
import sys
import time
import urllib.request
from collections import Counter
from datetime import datetime
from pathlib import Path

ANSI = re.compile(r"\x1b\[[0-9;]*m")
GAUGES = {
    "moq_relay_cache_used_bytes": "used",
    "moq_relay_cache_pinned_bytes": "pinned",
    "moq_relay_cache_capacity_bytes": "capacity",
}
TIME = re.compile(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+)Z")
FIRST_FRAME = re.compile(r"first frame.*?\bms=(\d+) group=(\d+)")
FRAME_GAP = re.compile(r"frame gap.*?\bms=(\d+)")
CONN = re.compile(r"conn\{id=(\d+) remote=[^ ]*:(\d+) ")
FIELD = re.compile(r'(\w+)=("[^"]*"|\S+)')
# A joiner starts up to one group (two seconds) behind live, so a first frame later than that
# waited on more than the next group's start.
TTFF_LIMIT_MS = 2000
MIB = 1 << 20


def scrape(url):
    try:
        with urllib.request.urlopen(url, timeout=1.0) as response:
            text = response.read().decode()
    except OSError:
        return None
    values = {}
    for line in text.splitlines():
        name, _, value = line.rpartition(" ")
        if name in GAUGES:
            values[GAUGES[name]] = int(float(value))
        elif name.startswith("moq_relay_bytes_total{"):
            values.setdefault("bytes", {})[name.removeprefix("moq_relay_bytes_total")] = int(float(value))
    return values


def sample(args):
    targets = [spec.split("=", 1) for spec in args.relays]
    start = time.monotonic()
    with open(args.out, "w") as out:
        tick = 0
        while tick <= args.seconds:
            for name, url in targets:
                values = scrape(url)
                if values is not None:
                    out.write(json.dumps({"t": tick, "relay": name, **values}) + "\n")
            out.flush()
            tick += 1
            time.sleep(max(0.0, start + tick - time.monotonic()))


def lines(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def log_lines(path):
    return ANSI.sub("", path.read_text()).splitlines() if path.exists() else []


def stamp(line):
    """A log line's wall-clock seconds, if it starts with a timestamp."""
    m = TIME.match(line)
    return datetime.fromisoformat(m.group(1) + "+00:00").timestamp() if m else None


def delta(records, field):
    if len(records) < 2:
        return 0
    return records[-1][field] - records[0][field]


def seconds(records):
    if len(records) < 2:
        return 0.0
    return (records[-1]["interval_end_ms"] - records[0]["interval_end_ms"]) / 1000


def latency(records):
    """Merged interval histogram percentiles over the lines given, never averaging percentiles."""
    buckets = Counter()
    for r in records:
        for index, count in r.get("latency_interval_histogram", {}).get("buckets", []):
            buckets[index] += count
    total = sum(buckets.values())
    if not total:
        return {}
    out = {}
    for name, p in (("p50", 50), ("p99", 99)):
        # Nearest rank, as `rs/moq-bench/src/stats.rs` computes it.
        rank, seen = max(1, (p * total + 99) // 100), 0
        for index in sorted(buckets):
            seen += buckets[index]
            if seen >= rank:
                out[name] = index
                break
    out["max"] = max(buckets)
    return out


def established(records):
    """The fewest subscriptions established in any report from the first with all of them up to
    the last, which only reports the shutdown."""
    target = records[-1]["subscriptions"]["target"] if records else 0
    up = [i for i, r in enumerate(records) if r["subscriptions"]["established"] >= target]
    if not target or not up:
        return 0
    return min(r["subscriptions"]["established"] for r in records[up[0] : max(up[0] + 1, len(records) - 1)])


def viewers(path, role, since):
    """One bench process's subscribers: groups lost over the whole run, groups given up or
    failed before a subscription's first frame, the stalls (frame gaps past 100 ms) its log
    shows from `since` (wall seconds), latency and receive rate after `since`, and every
    subscription's time to first frame."""
    records = lines(path / f"{role}.jsonl")
    log = log_lines(path / f"{role}.log")
    steady = [r for r in records if r["interval_start_ms"] >= since * 1000]
    gaps = [int(m.group(1)) for line in log if (m := FRAME_GAP.search(line)) and (stamp(line) or 0) >= since]
    firsts = [m for line in log if (m := FIRST_FRAME.search(line))]
    last = records[-1] if records else {}
    return {
        "subscriptions": last.get("subscriptions", {}).get("target", 0),
        # Every subscription read a whole group at once at some point.
        "ready": any(r.get("ready") for r in records),
        # And none dropped after, until the shutdown.
        "established_min": established(records),
        "lost_before_first_frame": sum("lost before first frame" in line for line in log),
        "groups_recv": last.get("groups_recv", 0),
        "groups_lost": last.get("groups_lost", 0),
        "stalls": len(gaps),
        "stall_max_ms": max(gaps, default=0),
        "latency_ms": latency(steady),
        "recv_mbps": round(delta(steady, "bytes_recv") * 8 / max(seconds(steady), 1e-9) / 1e6, 1),
        "first_frame_ms": sorted(int(m.group(1)) for m in firsts),
        "first_groups": sorted(int(m.group(2)) for m in firsts),
    }


def sessions(lines, ports):
    """Each relay session's bench process, by the UDP port it dialed from."""
    role = {}
    for line in lines:
        if "session accepted" in line and (m := CONN.search(line)):
            role[m.group(1)] = ports.get(m.group(2), "peer")
    return role


# The bench processes whose subscriptions read each kind of track. The origin's `peer` session
# (the edge) reads both, so it names neither.
READS = {"live-origin": "live", "live-edge": "live", "joiners": "live", "bulk-sub": "bulk"}


def first_starts(served, boards):
    """How each joiner session started the first group the edge served it, the one it read
    first since a bench reads in key order: `cache` from a cached copy whole, `warm` boarding
    where a warm head ended, or `frame N` boarding a flight there."""
    starts = {}
    for conn, groups in served.items():
        first = min(groups)
        board = next((b for c, g, b in boards if c == conn and g == first), None)
        if board is None:
            starts[conn] = (first, "cache")
        else:
            starts[conn] = (first, "warm" if board.get("warm") == "true" else f"frame {board.get('frame')}")
    return starts


def events(log, ports):
    """Count a relay's `moq_net::cache` debug events. Boards and flights go to the bench process
    whose session read them. Debt payments, which name a cache account, go to the kind of track
    (`live` or `bulk`) the relay served from that account to a known bench process, else
    `unknown`."""
    lines = log_lines(log)
    role = sessions(lines, ports)
    boards, paid, track_role, unread_pool = {}, {}, {}, {}
    # The live groups served to each joiner session, and every board in log order.
    served, boarded = {}, []
    for line in lines:
        if "moq_net::cache::" not in line:
            continue
        fields = {k: v.strip('"') for k, v in FIELD.findall(line)}
        if "debt paid" in line:
            tally = paid.setdefault(fields["track"], Counter())
            for tier in ("tier3", "tier2", "cold", "front", "flights", "warm", "other"):
                tally[tier] += int(fields.get(tier, 0))
            # What the whole pool held as this track shed bytes a reader had yet to take.
            if int(fields.get("tier2", 0)) or int(fields.get("flights", 0)):
                unread_pool.setdefault(fields["track"], []).append(int(fields.get("pool", 0)))
            continue
        m = CONN.search(line)
        conn = m.group(1) if m else None
        who = role.get(conn, "other")
        if "group served" in line:
            if who in READS:
                track_role.setdefault(fields["track"], READS[who])
            if who == "joiners":
                served.setdefault(conn, []).append(int(fields["group"]))
            continue
        tally = boards.setdefault(who, Counter())
        if "shed frame boarded" in line:
            boarded.append((conn, int(fields["group"]), fields))
            tally[f"board_{fields.get('outcome')}"] += 1
            if fields.get("warm") == "true":
                tally["warm_starts"] += 1
            # Shed from under a reader already riding a flight: it re-flies the same frames.
            if fields.get("aboard") == "true":
                tally["reflights"] += 1
            if fields.get("evicted") == "true":
                tally["board_evicted_copy"] += 1
            # A cached copy shed a frame mid-group its reader had yet to take: no warm head
            # ended there and no flight was ridden, so the group lost bytes a reader needed.
            elif fields.get("aboard") == "false" and fields.get("warm") == "false" and fields.get("frame") != "0":
                tally["shed_unread"] += 1
        elif "flight asked" in line:
            tally["flights_joined" if fields.get("joined") == "true" else "flights_started"] += 1
        elif "new group requested" in line:
            tally["refresh_requests"] += 1
    shed, pools = {}, {}
    for track, tally in paid.items():
        kind = track_role.get(track, "unknown")
        shed.setdefault(kind, Counter()).update(tally)
        pools.setdefault(kind, []).extend(unread_pool.get(track, []))
    starts = first_starts(served, boarded)
    return {
        "boards": {who: dict(sorted(t.items())) for who, t in sorted(boards.items())},
        "joiner_first_start": dict(sorted(Counter(how for _, how in starts.values()).items())),
        "joiner_first_groups": sorted(group for group, _ in starts.values()),
        "shed_mib": {who: {k: round(v / MIB, 1) for k, v in sorted(t.items())} for who, t in sorted(shed.items())},
        # The pool's median usage at the payments that shed Tier 2 or a flight's front.
        "pool_mib_at_unread_shed": {
            who: round(statistics.median(used) / MIB, 1) for who, used in sorted(pools.items()) if used
        },
    }


def pool(metrics, relay, warmup):
    rows = [m for m in metrics if m["relay"] == relay and m["t"] >= warmup]
    if not rows:
        return {}
    used = [m.get("used", 0) for m in rows]
    pinned = [m.get("pinned", 0) for m in rows]
    # Media bytes over the window: `subscriber` is what the relay took in from upstream,
    # `publisher` what it sent on.
    first, last = rows[0].get("bytes", {}), rows[-1].get("bytes", {})
    span = max(rows[-1]["t"] - rows[0]["t"], 1)
    mbps = {}
    for series, total in last.items():
        role = re.search(r'role="(\w+)"', series)
        if role:
            mbps[role.group(1)] = round((total - first.get(series, 0)) * 8 / span / 1e6, 1)
    return {
        "media_mbps": dict(sorted(mbps.items())),
        "used_mib": {"mean": round(statistics.mean(used) / MIB, 1), "max": round(max(used) / MIB, 1)},
        # In bytes: a few KiB pinned would round to nothing in MiB.
        "pinned_bytes": {"mean": round(statistics.mean(pinned)), "max": max(pinned)},
        "capacity_mib": round(rows[-1]["capacity"] / MIB, 1) if "capacity" in rows[-1] else None,
    }


def scenario(path, warmup):
    metrics = lines(path / "metrics.jsonl")
    ports = json.loads((path / "roles.json").read_text())
    # Wall-clock seconds the run's warm-up ends at: the relays' first log line starts the run.
    start = stamp(next(iter(log_lines(path / "origin.log")), "")) or 0
    since = start + warmup
    bulk = viewers(path, "bulk-sub", since)
    return {
        "live": {
            "origin": viewers(path, "live-origin", since),
            "edge": viewers(path, "live-edge", since),
            # A joiner's stalls count from its first frame. Its latency measures its own catch-up
            # from up to a group behind live, so its first frame stands in.
            "joiners": {k: v for k, v in viewers(path, "joiners", 0).items() if k not in ("latency_ms", "recv_mbps")},
        },
        "bulk": {k: v for k, v in bulk.items() if k not in ("latency_ms", "first_frame_ms", "first_groups")},
        "pool": {"origin": pool(metrics, "origin", warmup), "edge": pool(metrics, "edge", warmup)},
        "edge": events(path / "edge.log", ports),
        "origin": events(path / "origin.log", ports),
    }


def judge(name, r):
    failures = []
    for relay in ("origin", "edge"):
        if not r["pool"][relay]:
            failures.append(f"{name}: no /metrics samples from the {relay} relay")
    for where, live in [*r["live"].items(), ("bulk", r["bulk"])]:
        if not live["subscriptions"] or not live["ready"]:
            failures.append(f"{name}: {where} never established all {live['subscriptions']} subscriptions")
        elif live["established_min"] < live["subscriptions"]:
            failures.append(f"{name}: {where} fell to {live['established_min']} established subscriptions")
        if live["groups_lost"]:
            failures.append(f"{name}: {where} lost {live['groups_lost']} groups")
        if live["lost_before_first_frame"]:
            failures.append(f"{name}: {where} lost {live['lost_before_first_frame']} groups before a first frame")
    joiners = r["live"]["joiners"]
    if joiners["first_groups"] != r["edge"]["joiner_first_groups"]:
        failures.append(
            f"{name}: joiners first read groups {joiners['first_groups']}, "
            f"but the edge first served them {r['edge']['joiner_first_groups']}"
        )
    if len(joiners["first_frame_ms"]) < joiners["subscriptions"]:
        failures.append(f"{name}: a joiner never saw a frame")
    late = [ms for ms in joiners["first_frame_ms"] if ms > TTFF_LIMIT_MS]
    if late:
        failures.append(f"{name}: joiners waited {late} ms for a first frame (limit {TTFF_LIMIT_MS})")
    return failures


def report(args):
    run = Path(args.run)
    out, failures = {}, []
    for path in sorted(p for p in run.iterdir() if p.is_dir() and (p / "edge.toml").exists()):
        r = scenario(path, args.warmup)
        out[path.name] = r
        failures += judge(path.name, r)
        print(f"── {path.name} ──")
        print(json.dumps(r, indent=2))
    Path(args.out).write_text(json.dumps(out, indent=2) + "\n")
    for failure in failures:
        print(f"FAIL {failure}", file=sys.stderr)
    return 1 if failures else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    s = sub.add_parser("sample")
    s.add_argument("--out", required=True)
    s.add_argument("--seconds", type=int, required=True)
    s.add_argument("relays", nargs="+")
    r = sub.add_parser("report")
    r.add_argument("run")
    r.add_argument("--warmup", type=int, required=True)
    r.add_argument("--out", required=True)
    args = parser.parse_args()
    if args.command == "sample":
        sample(args)
        return 0
    return report(args)


if __name__ == "__main__":
    sys.exit(main())
