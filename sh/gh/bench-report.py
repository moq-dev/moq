#!/usr/bin/env python3
"""Convert measured nightly results into benchmark reports, record their history, and render it."""

import argparse
import csv
import html
import json
import math
import os
import re
import statistics
import time
import xml.etree.ElementTree as ElementTree
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import quote

BIGGER = {"MB/s", "MiB/s", "B/s", "ops/s", "frames/s", "frames", "vmaf"}
SMALLER = {
    "ns",
    "us",
    "µs",
    "ms",
    "s",
    "ms/MB",
    "x",
    "bytes",
    "B",
    "MiB",
    "packets",
    "streams",
    "instructions",
    "messages",
    "items",
}
ROOT = Path(__file__).resolve().parents[2]


def value(number):
    if isinstance(number, bool) or not isinstance(number, (int, float)) or not math.isfinite(number) or number < 0:
        raise ValueError(f"invalid measurement: {number!r}")
    return number


def checked(entries):
    if not isinstance(entries, list) or not entries:
        raise ValueError("a benchmark report must contain measured entries")
    names = set()
    for entry in entries:
        if not isinstance(entry, dict) or not isinstance(entry.get("name"), str) or not entry["name"]:
            raise ValueError(f"invalid benchmark entry: {entry!r}")
        if entry["name"] in names:
            raise ValueError(f"duplicate benchmark: {entry['name']}")
        names.add(entry["name"])
        if entry.get("unit") not in BIGGER | SMALLER:
            raise ValueError(f"unsupported measurement unit: {entry.get('unit')!r}")
        value(entry.get("value"))
    return entries


def write(path, entries):
    checked(entries)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(entries, indent=2) + "\n")


def swole_reports(directory):
    """Each label's swole `--report`, by the label its file is named for.

    swole's `bench` reports are schema version 2 through 6.
    """
    paths = sorted((directory / "swole").glob("*.json"))
    if not paths:
        raise ValueError(f"no swole reports in {directory / 'swole'}")
    reports = {}
    for path in paths:
        data = json.loads(path.read_text())
        schema = data.get("schema_version") if isinstance(data, dict) else None
        if (
            not isinstance(data, dict)
            or isinstance(schema, bool)
            or schema not in SWOLE_BENCH_SCHEMAS
            or data.get("mode") != "bench"
        ):
            raise ValueError(f"not a swole bench report of schema version 2-6: {path}")
        for field in ("clock_resolution_ns", "clock_overhead_ns"):
            if field in data:
                value(data[field])
        reports[path.stem] = data
    return reports


def nanoseconds(side, label):
    """A side's median nanoseconds per call."""
    time = side["time"]
    if time.get("unit") != "ns":
        raise ValueError(f"unexpected time unit in {label}: {time.get('unit')!r}")
    return value(time["value"])


def rust(directory):
    entries = []
    for label, data in swole_reports(directory).items():
        timed = [(name, benchmark["head"]) for name, benchmark in data["benchmarks"].items() if "head" in benchmark]
        # A label that timed nothing at this commit, as a target whose every case skipped, fails.
        if not timed:
            raise ValueError(f"swole timed no benchmark at this commit for {label}")
        for name, head in timed:
            entries.append(
                {
                    "name": f"rust/{label}/{name}",
                    "unit": "ns",
                    "value": nanoseconds(head, label),
                    # Times compare only on hosts sharing a fingerprint.
                    "extra": f"Median nanoseconds per call; {data['fingerprint']}",
                }
            )
    return checked(entries)


# A paired change whose whole 95% interval lies beyond this fails the nightly. Load that slows
# one side more than the other shifts a change past what its interval holds, which a hosted
# runner's neighbors can do, so the bar stays wide.
THRESHOLD_PCT = 10


SWOLE_BENCH_SCHEMAS = (2, 3, 4, 5, 6)
SWOLE_VERDICTS = {"unchanged", "inconclusive", "slower", "faster", "unresolved"}
SWOLE_UNRESOLVED_REASONS = {"mixed_window", "short_per_call_window", "timer_changed", "throughput_changed"}


def verdict(change):
    if change["lower"] > 1 + THRESHOLD_PCT / 100:
        return "regression"
    if change["upper"] < 1 - THRESHOLD_PCT / 100:
        return "faster"
    if change["lower"] >= 1 - THRESHOLD_PCT / 100 and change["upper"] <= 1 + THRESHOLD_PCT / 100:
        return "unchanged"
    return "inconclusive"


def parse_change(raw_change, schema_version, label, name):
    if not isinstance(raw_change, dict):
        raise ValueError(f"malformed change for rust/{label}/{name}: {raw_change!r}")
    has_verdict = "verdict" in raw_change
    raw_verdict = raw_change.get("verdict")
    if has_verdict:
        if raw_verdict not in SWOLE_VERDICTS:
            raise ValueError(f"unknown swole verdict for rust/{label}/{name}: {raw_verdict!r}")
    elif schema_version >= 4:
        raise ValueError(f"missing swole verdict for rust/{label}/{name} in schema v{schema_version}")

    bound_keys = ("value", "lower", "upper")
    present = [key for key in bound_keys if key in raw_change]

    if raw_verdict == "unresolved":
        reason = raw_change.get("reason")
        if reason not in SWOLE_UNRESOLVED_REASONS:
            raise ValueError(f"unknown unresolved reason for rust/{label}/{name}: {reason!r}")
        if reason == "timer_changed" and not present:
            return {"verdict": "unresolved", "reason": reason}
        if len(present) != len(bound_keys):
            raise ValueError(f"incomplete change bounds for rust/{label}/{name}: {raw_change!r}")
        change = {key: value(raw_change[key]) for key in bound_keys}
        if change["lower"] > change["upper"]:
            raise ValueError(f"inverted change bounds for rust/{label}/{name}: {change['lower']} > {change['upper']}")
        return {"change": change, "verdict": "unresolved", "reason": reason}

    if raw_change.get("reason") is not None:
        raise ValueError(f"unexpected reason on {raw_verdict!r} verdict for rust/{label}/{name}")
    if len(present) != len(bound_keys):
        raise ValueError(f"incomplete change bounds for rust/{label}/{name}: {raw_change!r}")
    change = {key: value(raw_change[key]) for key in bound_keys}
    if change["lower"] > change["upper"]:
        raise ValueError(f"inverted change bounds for rust/{label}/{name}: {change['lower']} > {change['upper']}")
    return {"change": change, "verdict": verdict(change)}


def unpaired(directory):
    """The base of each label whose pair failed and whose head nightly.sh then timed alone."""
    path = directory / "unpaired"
    if not path.exists():
        return {}
    labels = {}
    for line in path.read_text().splitlines():
        base, label = line.split()
        labels[label] = base
    return labels


def paired(directory, commit):
    """Combine each label's paired times under its trend series names; None when no label was paired."""
    reports = swole_reports(directory)
    alone = unpaired(directory)
    if missing := alone.keys() - reports.keys():
        raise ValueError(f"no swole report for unpaired labels: {sorted(missing)}")
    bases = {data.get("base") for label, data in reports.items() if label not in alone} | set(alone.values())
    if bases == {None}:
        return None
    if len(bases) != 1:
        raise ValueError(f"swole reports disagree on their paired base: {sorted(map(str, bases))}")
    if commit is None:
        raise ValueError(f"paired swole reports need the commit they measured in {directory / 'commit'}")
    cases = []
    for label, data in reports.items():
        if label in alone:
            # Its pair failed, so its head's times stand without a comparison.
            for name, benchmark in data["benchmarks"].items():
                head = benchmark.get("head")
                if head is None:
                    continue
                cases.append(
                    {
                        "name": f"rust/{label}/{name}",
                        "base_ns": None,
                        "current_ns": nanoseconds(head, label),
                        "verdict": "unpaired",
                    }
                )
            continue
        for name, benchmark in data["benchmarks"].items():
            base, head = benchmark.get("base"), benchmark.get("head")
            case = {
                "name": f"rust/{label}/{name}",
                "base_ns": nanoseconds(base, label) if base else None,
                "current_ns": nanoseconds(head, label) if head else None,
            }
            if "change" in benchmark:
                case.update(parse_change(benchmark["change"], data["schema_version"], label, name))
            elif base is None:
                case["verdict"] = "new"
            elif head is None:
                case["verdict"] = "removed"
            else:
                raise ValueError(f"swole paired rust/{label}/{name} without a change")
            cases.append(case)
    return {"commit": commit, "base": bases.pop(), "threshold_pct": THRESHOLD_PCT, "cases": cases}


def change_pct(ratio):
    return f"{100 * (ratio - 1):+.1f}%"


def gate(directory):
    """Print paired regressions and failed pairs; nonzero on any."""
    path = directory / "paired.json"
    if not path.exists():
        raise ValueError(f"no paired comparison in {directory}")
    comparison = json.loads(path.read_text())
    regressions = [case for case in comparison["cases"] if case["verdict"] == "regression"]
    alone = [case for case in comparison["cases"] if case["verdict"] == "unpaired"]
    lines = [
        f"Paired comparison of {comparison['commit'][:9]} against {comparison['base'][:9]}: "
        f"{len(regressions)} regressions beyond {comparison['threshold_pct']}%"
        + (f", {len(alone)} benchmarks whose pair failed and whose head timed alone" if alone else ""),
        "",
    ]
    lines += [f"- `{case['name']}`: its pair failed" for case in alone]
    for case in regressions:
        change = case["change"]
        lines.append(
            f"- `{case['name']}`: {change_pct(change['value'])} "
            f"(95% interval {change_pct(change['lower'])} to {change_pct(change['upper'])})"
        )
    text = "\n".join(lines) + "\n"
    print(text, end="")
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as stream:
            stream.write(text)
    return 1 if regressions or alone else 0


def measurement_unit(column):
    """The unit a benchmark CSV column measures, or None for a workload dimension."""
    if column in ("size_bytes", "peak_bytes", "wire_bytes", "retained_bytes"):
        return "bytes"
    # Named exactly: other benchmarks print frame and stream counts as workload dimensions.
    if column == "delivered_frames":
        return "frames"
    if column in ("evicted_streams", "announce_streams", "recovery_subscriptions", "peak_recoveries"):
        return "streams"
    # The video-quality rows' grade: a VMAF score, and the worst GoP boundary's pop ratio.
    if column in ("vmaf_mean", "vmaf_min"):
        return "vmaf"
    if column == "pop_ratio":
        return "x"
    if column == "mib_per_s" or column.endswith("_mib_per_s"):
        return "MiB/s"
    if column.endswith("_packets"):
        return "packets"
    if column.endswith("_messages"):
        return "messages"
    # Changes carried in messages, counted apart from the messages.
    if column.endswith("_items"):
        return "items"
    for unit in ("ns", "us", "ms"):
        if re.search(f"(^|_){unit}($|_per_)", column):
            return unit
    return None


def printed(text, name, where):
    """Read the CSV tables a benchmark printed: a header naming measured columns, then its rows."""
    entries, headers = [], None
    for line_number, line in enumerate(text.splitlines(), 1):
        row = [field.strip() for field in next(csv.reader([line]))]
        if len(row) > 1 and any(measurement_unit(field) for field in row):
            if len(set(row)) != len(row):
                raise ValueError(f"duplicate CSV headers: {where}:{line_number}")
            headers = row
            continue
        if not headers or not line.strip():
            continue
        if len(row) != len(headers):
            raise ValueError(f"malformed benchmark CSV: {where}:{line_number}")
        dimensions = "/".join(
            f"{key}={quote(field, safe='-_.~')}" for key, field in zip(headers, row) if measurement_unit(key) is None
        )
        for key, field in zip(headers, row):
            if unit := measurement_unit(key):
                entries.append({"name": f"{name}/{dimensions}/{key}", "unit": unit, "value": value(float(field))})
    if not entries:
        raise ValueError(f"benchmark produced no measurements: {where}")
    return entries


def javascript(directory):
    entries = [
        entry
        for path in sorted((directory / "raw").glob("*.csv"))
        for entry in printed(path.read_text(), f"js/{path.stem}", path)
    ]
    return checked(entries)


# The lines libtest's harness prints around, and during, each test's own output.
LIBTEST = re.compile(
    r"running \d+ tests?|test \S+ \.\.\. \w+|test \S+ has been running for over \d+ seconds"
    r"|test result: .*"
)


def rust_tests(directory):
    """Read each benchmark test's tables from the JUnit reports of nextest's bench profile."""
    reports = sorted((directory / "raw").glob("*.xml"))
    if not reports:
        raise ValueError(f"no nextest JUnit reports in {directory / 'raw'}")
    entries = []
    for path in reports:
        for case in ElementTree.parse(path).getroot().iter("testcase"):
            # A test binary is named `package` or `package::kind/target`. The test's module
            # path stays in its name, since modules of one package can name a test alike.
            package = case.get("classname").split("::", 1)[0]
            test = case.get("name").replace("::", "/")
            output = case.findtext("system-out") or ""
            text = "\n".join(line for line in output.splitlines() if not LIBTEST.fullmatch(line))
            # A capability skip emits only this marker, never an empty CSV table.
            if re.fullmatch(r"# benchmark skipped: [^\n]+", text.strip()):
                continue
            entries += printed(text, f"rust-test/{package}/{test}", f"{path.name} {package} {test}")
    return checked(entries)


def sizes(directory):
    """Record the nightly size report's shipping artifact bytes; its build times stay out, being noise."""
    report = json.loads((directory / "sizes.json").read_text())
    return checked(
        [
            {"name": f"size/{key}", "unit": "bytes", "value": value(size)}
            for key, size in sorted(report["bytes"].items())
        ]
    )


def video_quality(directory):
    """Each video-quality row's mean and minimum VMAF and worst pop ratio, from run.py's rows.json."""
    rows = json.loads((directory / "rows.json").read_text())["rows"]
    return checked(
        [
            {"name": f"video-quality/{row}/{column}", "unit": measurement_unit(column), "value": value(number)}
            for row, numbers in sorted(rows.items())
            for column, number in sorted(numbers.items())
        ]
    )


def completed(directory):
    """Yield each successful source, its measurements, any paired comparison and any external origin."""
    for source in sorted(directory.glob("bench-*")):
        # Other nightly artifacts share the prefix; only a recorded outcome marks a chart source.
        status = source / "outcome.json"
        if not status.exists():
            continue
        outcome = json.loads(status.read_text())["status"]
        if outcome not in {"success", "failure", "cancelled", "skipped"}:
            raise ValueError(f"invalid benchmark outcome: {source}")
        if outcome != "success":
            print(f"{source.name}: {outcome}; no point")
            continue
        report = source / "report.json"
        if not report.exists():
            raise ValueError(f"successful benchmark has no report: {source}")
        entries = checked(json.loads(report.read_text()))
        print(f"{source.name}: {len(entries)} measured entries")
        paired = source / "paired.json"
        origin = source / "origin.json"
        yield (
            source.name,
            entries,
            json.loads(paired.read_text()) if paired.exists() else None,
            json.loads(origin.read_text()) if origin.exists() else None,
        )


def prepare(directory, output):
    """Validate every completed source into one night's report.json and its paired comparisons."""
    entries, comparisons, imported = [], {}, {}
    for source, measured, comparison, origin in completed(directory):
        rows = [{**entry, "name": f"{source}/{entry['name']}"} for entry in measured]
        if origin:
            imported[source] = {**origin, "entries": rows}
        else:
            entries += rows
        if comparison is not None:
            comparisons[source] = comparison
    if entries:
        checked(entries)
    else:
        # The table still rebuilds from stored history and marks every source stale.
        print("no completed benchmark reports; no history point")
    output.mkdir(parents=True, exist_ok=True)
    (output / "imported.json").write_text(json.dumps(imported) + "\n")
    # Tonight's paired comparisons replace the published ones, even when none finished.
    (output / "paired.json").write_text(json.dumps({"sources": comparisons}, indent=2) + "\n")
    (output / "report.json").write_text(json.dumps(entries, indent=2) + "\n")


# Kixel Quest reads at most this many bytes of each inflated metrics file.
KIXEL_LIMIT = 8 << 20
# The measure an entry that is no benchmark CSV column records, by its unit; any other unit names its own.
MEASURES = {"ns": "time", "bytes": "size"}


def compact(number):
    """A measurement to six significant digits, far finer than its noise, so a night's fits Kixel Quest's limit."""
    rounded = float(f"{value(number):.6g}")
    return int(rounded) if rounded.is_integer() else rounded


def kixel(head, bases):
    """Kixel Quest's `metrics.json` for entries measured at the run's commit and, by commit, at paired bases.

    A benchmark CSV column becomes a measure of the row its other segments name, so a row's columns share one name.
    """
    units = {}

    def metrics(entries):
        result = {}
        for entry in checked(entries):
            benchmark, _, column = entry["name"].rpartition("/")
            # A CSV column is an identifier; a swole benchmark's name holds `::` and brackets.
            if not benchmark or not re.fullmatch(r"\w+", column) or measurement_unit(column) != entry["unit"]:
                benchmark, measure = entry["name"], MEASURES.get(entry["unit"], entry["unit"])
            else:
                measure = column
            if len(benchmark) > 1024 or len(measure) > 64:
                raise ValueError(f"name too long for Kixel Quest: {entry['name']}")
            # A column's name implies its unit, and MEASURES names no column, so a measure keeps one unit.
            units[measure] = entry["unit"]
            measures = result.setdefault(benchmark, {})
            if measure in measures:
                raise ValueError(f"duplicate measurement: {entry['name']}")
            measures[measure] = {"value": compact(entry["value"])}
        return result

    samples = [{"metrics": metrics(head)}]
    for commit, entries in sorted(bases.items()):
        if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", commit):
            raise ValueError(f"paired base is not a full commit ID: {commit!r}")
        samples.append({"commit": commit, "metrics": metrics(entries)})
    text = json.dumps({"units": units, "samples": samples}, separators=(",", ":"), ensure_ascii=False) + "\n"
    size = len(text.encode())
    if size > KIXEL_LIMIT:
        raise ValueError(f"metrics.json is {size} bytes, over the {KIXEL_LIMIT} Kixel Quest reads")
    print(f"metrics.json: {size} bytes of {KIXEL_LIMIT}")
    return text


def nightly_metrics(directory):
    """Kixel Quest's metrics of each successful source, with each paired comparison's base; None when none succeeded."""
    head, bases = [], {}
    for _, entries, comparison, origin in completed(directory):
        if origin and origin["commit"] != os.getenv("GITHUB_SHA"):
            bases.setdefault(origin["commit"], []).extend(entries)
        else:
            head += entries
        if comparison is not None:
            measured = [case for case in comparison["cases"] if case["base_ns"] is not None]
            bases.setdefault(comparison["base"], []).extend(
                {"name": case["name"], "unit": "ns", "value": case["base_ns"]} for case in measured
            )
    # A comparison whose base timed nothing, as one from before swole's harness, adds no base.
    return kixel(head, {commit: entries for commit, entries in bases.items() if entries}) if head else None


BASELINE = 7
TREND = 30


def order(commit):
    """Commits sort by their own timestamp, then by when the nightly recorded them."""
    return datetime.fromisoformat(commit["timestamp"].replace("Z", "+00:00")), commit["date"]


def load(path):
    """Read the compact history into commits by ID and each series' unit and values by commit ID.

    On disk, `commits` lists each recorded commit oldest first, and each series holds one value or
    null per commit from its first point (`first`, an index into `commits`) to its last, so names and
    commit IDs are stored once and a retired series costs only its own span.
    """
    data = json.loads(path.read_text())
    if data.get("version") != 1:
        raise ValueError(f"unrecognized benchmark history: {path}")
    commits = {commit["id"]: {"timestamp": commit["timestamp"], "date": commit["date"]} for commit in data["commits"]}
    if len(commits) != len(data["commits"]):
        raise ValueError(f"duplicate commit in benchmark history: {path}")
    series = {}
    for name, stored in data["series"].items():
        first, values = stored["first"], stored["values"]
        if not isinstance(first, int) or first < 0 or first + len(values) > len(data["commits"]):
            raise ValueError(f"series {name} spans commits outside {path}")
        points = {
            data["commits"][first + offset]["id"]: value(number)
            for offset, number in enumerate(values)
            if number is not None
        }
        series[name] = {"unit": stored["unit"], "points": points}
    return {"commits": commits, "series": series}


def save(path, stored):
    """Write the compact history, dropping commits and series left without a value."""
    series = {name: entry for name, entry in sorted(stored["series"].items()) if entry["points"]}
    used = {commit for entry in series.values() for commit in entry["points"]}
    ids = sorted(used, key=lambda commit: order(stored["commits"][commit]))
    position = {commit: index for index, commit in enumerate(ids)}
    spans = {}
    for name, entry in series.items():
        indices = sorted(position[commit] for commit in entry["points"])
        spans[name] = {
            "unit": entry["unit"],
            "first": indices[0],
            "values": [entry["points"].get(ids[index]) for index in range(indices[0], indices[-1] + 1)],
        }
    data = {"version": 1, "commits": [{"id": commit, **stored["commits"][commit]} for commit in ids], "series": spans}
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, separators=(",", ":")) + "\n")


def store(stored, commit, timestamp, date, entries):
    """Record one run's entries at a commit; a re-run of the commit replaces the points it measured."""
    stored["commits"][commit] = {"timestamp": timestamp, "date": date}
    for entry in entries:
        series = stored["series"].setdefault(entry["name"], {"unit": entry["unit"], "points": {}})
        # A series that changed its unit starts its history over.
        if series["unit"] != entry["unit"]:
            series.update(unit=entry["unit"], points={})
        series["points"][commit] = value(entry["value"])


def imports(report):
    """Read the measurements imported alongside this run's reports."""
    path = report.with_name("imported.json")
    return json.loads(path.read_text()) if path.exists() else {}


def record(path, report, commit, timestamp, date=None):
    """Record each source at the commit it measured."""
    stored = load(path)
    for source in imports(report).values():
        store(stored, source["commit"], source["timestamp"], source["date"], checked(source["entries"]))
    entries = json.loads(report.read_text())
    if entries:
        store(stored, commit, timestamp, round(time.time() * 1000) if date is None else date, checked(entries))
    save(path, stored)


def history(path):
    """Read the stored history into each series' points, oldest first."""
    stored = load(path)
    series = {}
    for name, entry in stored["series"].items():
        points = [
            {
                "commit": commit,
                "order": order(stored["commits"][commit]),
                "date": stored["commits"][commit]["date"],
                "unit": entry["unit"],
                "value": number,
            }
            for commit, number in entry["points"].items()
        ]
        series[name] = sorted(points, key=lambda point: point["order"])
    return series


def assess(points):
    """Compare the newest point with the median of the previous BASELINE, scaled by their own spread."""
    unit = points[-1]["unit"]
    # A series that changed its unit starts its history over.
    values = [point["value"] for point in points if point["unit"] == unit]
    row = {"unit": unit, "latest": values[-1], "values": values[-TREND:], "count": len(values)}
    previous = values[-BASELINE - 1 : -1]
    if len(previous) < BASELINE:
        return row
    baseline = statistics.median(previous)
    spread = statistics.median(abs(number - baseline) for number in previous)
    delta = values[-1] - baseline
    row.update(
        baseline=baseline, delta=delta, relative=abs(delta) / baseline if baseline else math.inf if delta else 0.0
    )
    if abs(delta) > max(0.1 * baseline, 3 * spread):
        row["flag"] = "better" if (delta > 0) == (unit in BIGGER) else "worse"
    return row


def sparkline(values):
    low, high = min(values), max(values)
    points = " ".join(
        f"{index * 3},{15 - round(14 * (number - low) / (high - low)) if high > low else 8}"
        for index, number in enumerate(values)
    )
    return f'<svg width="87" height="16"><polyline points="{points}"/></svg>'


def number(amount, unit):
    text = f"{amount:,.0f}" if abs(amount) >= 1000 else f"{amount:.4g}"
    return f"{text} {html.escape(unit)}"


def table(rows):
    if not rows:
        return ""
    body = []
    for row in rows:
        unit = row["unit"]
        if "baseline" not in row:
            change, baseline = f"{row['count']} of {BASELINE + 1} points", ""
        else:
            baseline = number(row["baseline"], unit)
            change = (
                f"{100 * row['delta'] / row['baseline']:+.1f}%"
                if row["baseline"]
                else ("+" if row["delta"] > 0 else "") + number(row["delta"], unit)
            )
        status = row.get("flag", "muted" if row["stale"] or "baseline" not in row else "")
        body.append(
            f"<tr><td>{html.escape(row['name'])}<td>{number(row['latest'], unit)}<td>{baseline}"
            f'<td class="{status}">{change}<td>{sparkline(row["values"])}'
        )
    return (
        "<table><thead><tr><th>Series<th>Latest<th>Baseline<th>Change<th>Trend</thead><tbody>"
        + "\n".join(body)
        + "</tbody></table>"
    )


def paired_table(cases):
    body = []
    for case in sorted(
        cases,
        key=lambda case: -abs(case["change"]["value"] - 1) if case.get("change") is not None else 0,
    ):
        sides = [number(case[side], "ns") if case[side] is not None else "" for side in ("base_ns", "current_ns")]
        status = {"regression": "worse", "faster": "better"}.get(case["verdict"], "")
        if change := case.get("change"):
            median, interval = (
                change_pct(change["value"]),
                f"{change_pct(change['lower'])} to {change_pct(change['upper'])}",
            )
        else:
            median, interval = case["verdict"], ""
        if case["verdict"] == "unresolved":
            median = f"unresolved ({html.escape(case.get('reason') or 'unknown reason')})"
            if change := case.get("change"):
                interval = f"{change_pct(change['lower'])} to {change_pct(change['upper'])}"
            else:
                interval = "-"
        body.append(
            f'<tr class="paired"><td>{html.escape(case["name"])}<td>{sides[0]}<td>{sides[1]}'
            f'<td class="{status}">{median}<td>{interval}'
        )
    return (
        "<table><thead><tr><th>Series<th>Base<th>Current<th>Change<th>95% interval</thead><tbody>"
        + "\n".join(body)
        + "</tbody></table>"
    )


# Paired verdicts by section: open sections hold what needs a look tonight.
PAIRED_SECTIONS = [
    ({"regression"}, "Regressions", True),
    ({"unpaired"}, "Pair failed, timed alone", True),
    ({"faster"}, "Faster", True),
    ({"new", "removed"}, "Measured on one side only", False),
    ({"inconclusive"}, "Inconclusive", False),
    ({"unchanged"}, "Unchanged", False),
    ({"unresolved"}, "Unresolved", True),
]


def paired_section(path):
    """Render the run's paired comparisons, its commit against its base, per source; empty when unpaired."""
    if path is None:
        return ""
    sources = json.loads(path.read_text())["sources"]
    if not sources:
        return ""
    cases, notes = [], []
    for source, comparison in sorted(sources.items()):
        commit, base = comparison["commit"], comparison["base"]
        notes.append(
            f'{html.escape(source)}: <a href="https://github.com/moq-dev/moq/compare/{base}...{commit}">'
            f"{base[:9]}...{commit[:9]}</a>"
        )
        cases += [{**case, "name": f"{source}/{case['name']}"} for case in comparison["cases"]]
    threshold = comparison["threshold_pct"]
    parts = [
        f"""<h2>Paired comparison</h2>
<p>Each source built the base commit beside this one and timed both on one runner with swole,
in alternating pairs of samples. A change is the median of the pairs' ratios with its 95% interval, and fails
the weekly run when the whole interval is more than {threshold}% slower. A label whose pair failed lists its head's
times alone, as unpaired, and fails the weekly run too. {"; ".join(notes)}</p>"""
    ]
    for verdicts, label, flagged in PAIRED_SECTIONS:
        rows = [case for case in cases if case["verdict"] in verdicts]
        if rows or flagged:
            attributes = ' open class="flagged"' if flagged else ""
            parts.append(
                f"<details{attributes}><summary>{label} ({len(rows)})</summary>"
                f"{paired_table(rows) if rows else ''}</details>"
            )
    return "\n".join(parts) + "\n<h2>Weekly trend</h2>\n"


def scorecard(latest, stale):
    """Select fixed workloads by exact history name. Keep the unrounded measurements for citations."""
    samples = {}

    def row(label, unit, *names):
        # Every column in a row comes from the same source's newest run.
        point = next((latest[name] for name in names if name in latest), None)
        if point is None:
            return ""
        source = names[0].split("/", 1)[0]
        commit = point["commit"]
        date = datetime.fromtimestamp(point["date"] / 1000, timezone.utc).date().isoformat()
        status = "stale · " if source in stale else ""
        recorded = f'{status}<a href="https://github.com/moq-dev/moq/commit/{html.escape(commit)}">{date}</a>'
        cells = []
        for name in names:
            if name not in latest:
                cells.append("<td>-")
                continue
            if latest[name]["unit"] != unit:
                raise ValueError(f"expected {unit} for {name}")
            amount = latest[name]["value"]
            samples[name.split("/", 1)[1]] = {
                "series": name,
                "value": amount,
                "unit": unit,
                "commit": commit,
                "commit_recorded": date,
                "stale": source in stale,
            }
            if unit == "ns":
                display = f"{amount / 1e6:.2f} ms"
            elif unit == "vmaf":
                display = f"{amount:.2f}"
            else:
                display = f"{amount:,.0f}"
            cells.append(f"<td>{display}")
        return f"<tr><td>{label}{''.join(cells)}<td>{recorded}"

    bundles = "".join(
        row(bundle, "bytes", *(f"bench-size/size/js/{bundle}/{kind}" for kind in ("raw", "gzip", "brotli")))
        for bundle in ("net", "hang", "watch", "watch-ui", "publish")
    )
    target = "x86_64-unknown-linux-gnu"
    results = "".join(
        row(
            f"{binary} · Linux x86-64 .tar.gz (bytes)",
            "bytes",
            f"bench-size/size/release/{pkg}-{target}/{pkg}-{target}.tar.gz",
        )
        for binary, pkg in (("moq-relay", "moq-relay"), ("moq", "moq-cli"))
    )
    results += row(
        "Relay · 256 publishers, 256 viewers",
        "ns",
        "bench-rust-relay/rust/relay/rs/moq-relay/benches/session.rs::session_delivery_scale"
        "[moq-lite-07/relays=1/publishers=256/broadcasts=1/viewers=256/watch=1/frame=64]",
    )
    results += row(
        "Session model · 1 publisher, 64 viewers, 1 worker",
        "ns",
        "bench-rust-session/rust/net-session/rs/moq-net/benches/session.rs::session_fanout_threads[moq-lite-07/workers=1]",
    )
    for clip in ("screen", "zoom"):
        results += row(
            f"OpenH264 · {clip} (mean VMAF)",
            "vmaf",
            f"bench-video-quality/video-quality/encode/openh264/{clip}/vmaf_mean",
        )

    tables = ""
    if bundles:
        tables += (
            "<div><table><thead><tr><th>JS first load (bytes)<th>Raw<th>Gzip<th>Brotli<th>Commit recorded (UTC)</thead>"
            f"<tbody>{bundles}</tbody></table></div>"
        )
    if results:
        tables += (
            "<div><table><thead><tr><th>Workload<th>Result<th>Commit recorded (UTC)</thead>"
            f"<tbody>{results}</tbody></table></div>"
        )
    return (
        f"""<section id="headline"><h2>Headline Scorecard</h2>
<p><a href="https://doc.moq.dev/benchmarks">Conditions and reproduction</a> · <a href="headline.json">headline.json</a>
· Rust times are medians per in-memory moq-lite-07 round. All results for a commit share its recording date.</p>
<div class="scores">{tables or "No headline measurements available."}</div></section>""",
        samples,
    )


def regressions(path, commit=None, now=None, paired_path=None):
    """Render the report and return the headline measurements used in it."""
    series = history(path)
    if not series:
        raise ValueError("no benchmark history to publish")
    now = time.time() if now is None else now
    if commit is None:
        commit = max((points[-1] for points in series.values()), key=lambda point: point["order"])["commit"]
    # A source records every series or none, so a series missing from its source's newest run was retired.
    sources = {}
    for name, points in series.items():
        source = name.split("/", 1)[0]
        if source not in sources or sources[source]["order"] < points[-1]["order"]:
            sources[source] = points[-1]
    # Only imports selected for this run are current. Without a retained report
    # the prior measurement stays in history, but cannot trigger a new flag.
    origins = {name: data["commit"] for name, data in imports(paired_path).items()} if paired_path else {}
    stale = {name for name, point in sources.items() if point["commit"] != origins.get(name, commit)}
    latest = {}
    flagged, sections = [], {source: [] for source in sorted(sources)}
    for name, points in sorted(series.items()):
        source = name.split("/", 1)[0]
        if points[-1]["commit"] != sources[source]["commit"]:
            continue
        latest[name] = points[-1]
        row = {**assess(points), "name": name, "stale": source in stale}
        if row["stale"]:
            row.pop("flag", None)
        (flagged if "flag" in row else sections[source]).append(row)
    flagged.sort(key=lambda row: -row["relative"])
    parts = []
    for flag, label in [("worse", "Regressions"), ("better", "Improvements")]:
        rows = [row for row in flagged if row["flag"] == flag]
        parts.append(f'<details open class="flagged"><summary>{label} ({len(rows)})</summary>{table(rows)}</details>')
    for source, rows in sections.items():
        newest = sources[source]
        label = f"{html.escape(source)} ({len(rows)})"
        if source in stale:
            measured = datetime.fromtimestamp(newest["date"] / 1000, timezone.utc)
            days = math.floor((now - newest["date"] / 1000) / 86400)
            label += (
                f' <span class="muted">stale: last measured {measured:%Y-%m-%d} at '
                f"{newest['commit'][:9]}, {days} days ago</span>"
            )
        parts.append(f"<details><summary>{label}</summary>{table(rows)}</details>")
    headline, samples = scorecard(latest, stale)
    return (
        f"""<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>MoQ benchmarks</title>
<style>
html{{background:#fff;color:#192b39}}
body{{font:15px system-ui;max-width:72rem;margin:2rem auto;padding:0 1rem;line-height:1.4}}a{{color:#066fbb}}
summary{{font-weight:600;margin:1rem 0 .3rem;cursor:pointer}}table{{border-collapse:collapse;width:100%;
table-layout:fixed}}th,td{{padding:.1rem .5rem;text-align:right;white-space:nowrap}}th{{width:9rem}}
th:first-child{{width:auto}}th:last-child{{width:6rem}}th:first-child,td:first-child{{text-align:left}}
td:first-child{{word-break:break-all;white-space:normal;font:13px ui-monospace,monospace}}
tr:nth-child(even){{background:#f6f6f6}}
td{{font-variant-numeric:tabular-nums}}polyline{{fill:none;stroke:#555}}.worse{{background:#fcc}}
.better{{background:#cec}}.muted{{color:#888;font-weight:400}}input{{font:inherit;width:100%;padding:.3rem}}
.scores{{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,33rem),1fr));gap:1rem}}
.scores div,details{{overflow-x:auto}}.scores table{{table-layout:auto;font-size:14px;height:100%}}
.scores th,.scores td{{width:auto;padding:.4rem}}.scores td:first-child{{font:inherit;word-break:normal}}
.scores th{{background:#153e5a;color:white}}
@media(max-width:32rem){{.scores th,.scores td{{padding:.3rem .15rem;font-size:12px}}
.scores th,.scores td:last-child{{white-space:normal}}.scores a{{white-space:nowrap}}}}
</style>
<h1>MoQ weekly benchmarks</h1>
{headline}
<h2>Regression report</h2>
<p>Weekly <a href="https://github.com/moq-dev/moq/commit/{commit}">{commit[:9]}</a>, {len(flagged)} flagged
of {sum(map(len, sections.values())) + len(flagged)} series. Each series compares its newest point with the median
of its previous {BASELINE}. Red is worse and green is better by more than 10% and 3 times that window's median
absolute deviation. Grey rows lack history or come from a source missing from this run.
<a href="https://github.com/moq-dev/moq/blob/main/bench/weekly/README.md">Metrics and local
reproduction</a></p>
<input id="filter" type="search" placeholder="Filter series">
{paired_section(paired_path)}{"".join(parts)}
<script>
const filter = document.getElementById('filter');
filter.oninput = () => {{
  const query = filter.value.toLowerCase();
  for (const row of document.querySelectorAll('details tbody tr')) {{
    row.hidden = !row.cells[0].textContent.toLowerCase().includes(query);
  }}
  for (const section of document.querySelectorAll('details')) {{
    section.open = query !== '' || section.classList.contains('flagged');
  }}
}};
</script>
</html>
""",
        samples,
    )


def index(path, output, commit=None, paired_path=None):
    """Render the table from the history at PATH into OUTPUT, the site's bench/ directory."""
    output.mkdir(parents=True, exist_ok=True)
    if paired_path is not None:
        (output / "paired.json").write_text(paired_path.read_text())
    page, samples = regressions(path, commit, paired_path=paired_path)
    (output / "index.html").write_text(page)
    (output / "headline.json").write_text(json.dumps(samples, indent=2) + "\n")
    # The table replaced github-action-benchmark's chart pages, whose URLs redirect to it.
    for kind in ("costs", "rates"):
        (output / kind).mkdir(exist_ok=True)
        (output / kind / "index.html").write_text(
            '<!doctype html><meta charset="utf-8"><meta http-equiv="refresh" content="0; url=../">'
            '<title>MoQ benchmarks</title><a href="../">MoQ benchmarks</a>\n'
        )


def root(site):
    """Write the site's landing page, listing every report directory by its page title."""
    reports = []
    for page in sorted(site.glob("*/index.html")):
        title = re.search(r"<title>(.*?)</title>", page.read_text(), re.S)
        label = title.group(1).strip() if title else page.parent.name
        reports.append(f'<li><a href="{page.parent.name}/">{html.escape(label)}</a></li>')
    (site / "index.html").write_text(
        """<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>MoQ reports</title>
<style>body{font:18px system-ui;max-width:48rem;margin:4rem auto;padding:0 1rem;line-height:1.6}a{color:#066fbb}</style>
<h1>MoQ reports</h1>
<ul>"""
        + "".join(reports)
        + """</ul>
<p><a href="https://github.com/moq-dev/moq/actions/workflows/weekly.yml">Weekly runs</a></p>
</html>
"""
    )
    (site / ".nojekyll").touch()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("rust", "rust-test", "js", "size", "video-quality", "prepare", "nightly-metrics"):
        sub = commands.add_parser(command)
        sub.add_argument("directory", type=Path)
        sub.add_argument("output", type=Path)
    sub = commands.add_parser("status")
    sub.add_argument("status", choices=("success", "failure", "cancelled", "skipped"))
    sub.add_argument("directory", type=Path)
    sub = commands.add_parser("gate")
    sub.add_argument("directory", type=Path)
    sub = commands.add_parser("record", help="append a prepared report.json to the history")
    sub.add_argument("history", type=Path)
    sub.add_argument("report", type=Path)
    sub.add_argument("--commit", required=True, help="the commit the night measured")
    sub.add_argument("--timestamp", required=True, help="that commit's ISO 8601 commit time")
    sub = commands.add_parser("index", help="render the table from the history into the site's bench/ directory")
    sub.add_argument("history", type=Path)
    sub.add_argument("output", type=Path)
    sub.add_argument("--commit", help="the nightly commit; sources without a point for it are stale")
    sub.add_argument("--paired", type=Path, help="the night's prepared paired comparisons")
    sub = commands.add_parser("root", help="write the site's landing page")
    sub.add_argument("site", type=Path)
    args = parser.parse_args()
    if args.command == "rust":
        write(args.output, rust(args.directory))
        # The commit the run measured, which the run records as it starts: the checkout
        # converting it may have moved on since.
        path = args.directory / "commit"
        commit = path.read_text().strip() if path.exists() else None
        if (comparison := paired(args.directory, commit)) is not None:
            args.output.with_name("paired.json").write_text(json.dumps(comparison, indent=2) + "\n")
    elif args.command == "gate":
        raise SystemExit(gate(args.directory))
    elif args.command == "rust-test":
        write(args.output, rust_tests(args.directory))
    elif args.command == "js":
        write(args.output, javascript(args.directory))
    elif args.command == "size":
        write(args.output, sizes(args.directory))
    elif args.command == "video-quality":
        write(args.output, video_quality(args.directory))
    elif args.command == "prepare":
        prepare(args.directory, args.output)
    elif args.command == "nightly-metrics":
        text = nightly_metrics(args.directory)
        if text is not None:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(text)
    elif args.command == "status":
        args.directory.mkdir(parents=True, exist_ok=True)
        (args.directory / "outcome.json").write_text(json.dumps({"status": args.status}) + "\n")
    elif args.command == "record":
        record(args.history, args.report, args.commit, args.timestamp)
    elif args.command == "index":
        index(args.history, args.output, args.commit, args.paired)
    else:
        root(args.site)


if __name__ == "__main__":
    main()
