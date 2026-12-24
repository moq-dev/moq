#!/usr/bin/env python3
"""Encode and transcode the video corpus, score every frame with VMAF, and grade each row.

`run.sh` builds the codec tool and calls this; see README.md for the rows, the
corpus, and the budgets.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import analyze

DIR = Path(__file__).resolve().parent
ROOT = DIR.parents[1]
CORPUS = DIR / "corpus.json"
BUDGETS = DIR / "budgets.json"

# The private bucket's S3 endpoint and name; see infra/README.md, "Bootstrapping the video corpus".
PRIVATE_ENDPOINT = "https://dd618f5dbd5da77b8296f1613c301f5c.r2.cloudflarestorage.com/corpus-private-moq-dev"
PRIVATE_PROBE = "probe.txt"

KINDS = ("encode", "transcode", "resubscribe", "fetch")
# The tool's `--demand` for each kind that transcodes; see README.md, "Rows".
DEMANDS = {"transcode": "steady", "resubscribe": "resubscribe", "fetch": "fetch"}


def log(message):
    print(message, file=sys.stderr, flush=True)


def run(*command, **options):
    """Run a command, failing loudly with its output when it fails."""
    result = subprocess.run([str(part) for part in command], capture_output=True, text=True, **options)
    if result.returncode != 0:
        raise SystemExit(f"{' '.join(str(part) for part in command)} failed ({result.returncode}):\n{result.stderr}")
    return result.stdout


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def load_corpus():
    clips = json.loads(CORPUS.read_text())["clips"]
    names = [clip["name"] for clip in clips]
    if len(set(names)) != len(names):
        raise SystemExit(f"{CORPUS}: duplicate clip names")
    for clip in clips:
        sources = [key for key in ("synthetic", "open", "private") if key in clip]
        if len(sources) != 1:
            raise SystemExit(f"{CORPUS}: {clip['name']} needs exactly one of synthetic, open, or private")
    return clips


def private_credentials():
    key, secret = os.environ.get("CORPUS_R2_ACCESS_KEY_ID", ""), os.environ.get("CORPUS_R2_SECRET_ACCESS_KEY", "")
    if not key or not secret:
        raise SystemExit("reading the private corpus needs CORPUS_R2_ACCESS_KEY_ID and CORPUS_R2_SECRET_ACCESS_KEY")
    return key, secret


def fetch(url, path, private=False):
    """Download `url` to `path` with curl, signing it for the private bucket."""
    command = ["curl", "--fail", "--silent", "--show-error", "--location", "--retry", "3", "-o", path]
    config = None
    if private:
        key, secret = private_credentials()
        # The key rides a config on stdin, never the command line another process could read.
        command += ["--aws-sigv4", "aws:amz:auto:s3", "--config", "-"]
        config = f'user = "{key}:{secret}"\n'
    command.append(url)
    result = subprocess.run(command, input=config, capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(f"could not fetch {url} ({result.returncode}): {result.stderr.strip()}")


def blob(clip, cache):
    """The clip's stored file, fetched into `cache` and checked against the manifest's sha256."""
    if "open" in clip:
        entry, url = clip["open"], clip["open"]["url"]
    else:
        entry = clip["private"]
        url = f"{PRIVATE_ENDPOINT}/{entry['key']}"
    path = cache / entry["sha256"]
    if path.exists() and sha256(path) == entry["sha256"]:
        return path
    cache.mkdir(parents=True, exist_ok=True)
    # Its own name, since runs beside each other share the cache.
    partial = path.with_suffix(f".{os.getpid()}.part")
    log(f"fetching {clip['name']} from {url}")
    fetch(url, partial, private="private" in clip)
    digest = sha256(partial)
    if digest != entry["sha256"]:
        partial.unlink()
        raise SystemExit(f"{clip['name']}: {url} has sha256 {digest}, but the manifest records {entry['sha256']}")
    partial.rename(path)
    return path


def y4m_header(path):
    with open(path, "rb") as stream:
        tokens = stream.readline().decode().split()
    fields = {token[0]: token[1:] for token in tokens[1:]}
    return int(fields["W"]), int(fields["H"]), fields["F"]


def materialize(clip, directory, cache):
    """Write the clip as Y4M into `directory`, checking it against the manifest's geometry."""
    path = directory / f"{clip['name']}.y4m"
    common = ["-frames:v", clip["frames"], "-pix_fmt", "yuv420p", "-f", "yuv4mpegpipe", "-y", path]
    if "synthetic" in clip:
        run("ffmpeg", "-v", "error", "-f", "lavfi", "-i", clip["synthetic"], *common)
    else:
        run("ffmpeg", "-v", "error", "-i", blob(clip, cache), *common)
    width, height, rate = y4m_header(path)
    expected = (clip["width"], clip["height"], clip["rate"])
    if (width, height, rate) != expected:
        raise SystemExit(f"{clip['name']}: decoded {width}x{height} at {rate}, but the manifest records {expected}")
    frames = (path.stat().st_size - len(open(path, "rb").readline())) // (width * height * 3 // 2 + 6)
    if frames != clip["frames"]:
        raise SystemExit(f"{clip['name']}: {frames} frames, but the manifest records {clip['frames']}")
    return path


def rows(clips, kinds, backends):
    """Every row to run, as (row id, kind, backend, clip, step) in run order."""
    # An on-demand row is graded against the steady transcode of the same clip.
    if set(kinds) & {"resubscribe", "fetch"}:
        kinds = [*kinds, "transcode"]
    result = []
    for backend in backends:
        for clip in clips:
            if "encode" in kinds:
                result.append((f"encode/{backend}/{clip['name']}", "encode", backend, clip, 0))
                if clip.get("step"):
                    result.append((f"encode/{backend}/{clip['name']}+step", "encode", backend, clip, clip["step"]))
            for kind in DEMANDS:
                if kind in kinds:
                    result.append((f"{kind}/{backend}/{clip['name']}", kind, backend, clip, 0))
    return result


def vmaf(reference, distorted, output, threads):
    run(
        "vmaf",
        "--reference",
        reference,
        "--distorted",
        distorted,
        "--json",
        "--output",
        output,
        "--threads",
        threads,
        "--quiet",
    )
    return [frame["metrics"]["vmaf"] for frame in json.loads(Path(output).read_text())["frames"]]


def score(tool, reference, distorted, track, directory, threads, clip, step=0):
    """Score one track's decoded pictures against their references, returning its report."""
    scores = vmaf(reference, distorted, directory / "vmaf.json", threads)
    run(tool, "compare", "--reference", reference, "--distorted", distorted, "--output", directory / "changes.json")
    changes = json.loads((directory / "changes.json").read_text())
    records = analyze.frames(track["frames"], track["decoded"], scores, changes)
    return report(track["name"], records, clip["frames"], clip, step)


def report(encoder, records, end, clip, step=0):
    """One row's report: its frames up to the clip's frame `end`, their reduction to GoPs, and its numbers."""
    groups = analyze.gops(records)
    numbers = analyze.summary(records, groups)
    numerator, denominator = (int(part) for part in clip["rate"].split(":"))
    numbers["kbps"] = analyze.kbps(records, end, numerator / denominator)
    return {"encoder": encoder, "step": step, "summary": numbers, "gops": groups, "frames": records}


def upscale(path, width, height, output):
    """Bicubic-upscale a rung to the source's size, as VMAF compares pictures at one size."""
    run(
        "ffmpeg",
        "-v",
        "error",
        "-i",
        path,
        "-vf",
        f"scale={width}:{height}:flags=bicubic+accurate_rnd+full_chroma_int+bitexact",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "yuv4mpegpipe",
        "-y",
        output,
    )


def run_encode(tool, clip, clip_path, row, backend, step, directory, threads):
    run(tool, "encode", "--input", clip_path, "--output", directory, "--backend", backend, "--step", step)
    track = json.loads((directory / "frames.json").read_text())
    scored = score(tool, directory / "reference.y4m", directory / "decoded.y4m", track, directory, threads, clip, step)
    for name in ("reference.y4m", "decoded.y4m"):
        (directory / name).unlink()
    return {row: (directory, scored)}


def run_transcode(tool, clip, clip_path, row, kind, backend, directory, threads):
    """Each rung's report, by row name. A fetch run is two rows: the fetched groups, and the splice onto live."""
    run(
        tool,
        "transcode",
        "--input",
        clip_path,
        "--output",
        directory,
        "--backend",
        backend,
        "--demand",
        DEMANDS[kind],
    )
    source = json.loads((directory / "source.json").read_text())
    reports = {}
    for path in sorted(directory.glob("*p.json"), key=lambda path: int(path.stem[:-1])):
        label = path.stem
        track = json.loads(path.read_text())
        rung = directory / label
        rung.mkdir()
        upscaled = rung / "upscaled.y4m"
        upscale(directory / f"{label}.y4m", source["width"], source["height"], upscaled)
        scored = score(tool, directory / f"{label}.reference.y4m", upscaled, track, rung, threads, clip)
        if kind == "fetch":
            fetched, splice = analyze.split(scored["frames"], track["live"])
            reports[f"{row}/{label}"] = (rung, report(track["name"], fetched, track["live"], clip))
            joined = rung / "splice"
            joined.mkdir()
            reports[f"splice/{backend}/{row.rsplit('/', 1)[1]}/{label}"] = (
                joined,
                report(track["name"], splice, clip["frames"], clip),
            )
        else:
            reports[f"{row}/{label}"] = (rung, scored)
        upscaled.unlink()
        (directory / f"{label}.y4m").unlink()
        (directory / f"{label}.reference.y4m").unlink()
    (directory / "source.y4m").unlink()
    if not reports:
        raise SystemExit(f"the transcoder advertised no rung for {clip_path.name}")
    return reports


def plot(report, title, path):
    """An SVG of each frame's VMAF over its size, with each keyframe marked."""
    frames, width, top, height, gap = report["frames"], 960, 30, 200, 70
    low = min(80.0, min(frame["vmaf"] for frame in frames) - 2)
    span = max(frames[-1]["index"], 1)
    largest = max(frame["bytes"] for frame in frames) or 1

    def x(index):
        return 50 + (width - 60) * index / span

    def y(score):
        return top + height * (100 - score) / (100 - low)

    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{top + height + gap + 80}" '
        'font-family="sans-serif" font-size="11">',
        f'<text x="50" y="18" font-size="13">{title}</text>',
        f'<text x="4" y="{top + 8}">100</text><text x="4" y="{top + height}">{low:.0f}</text>',
        f'<rect x="50" y="{top}" width="{width - 60}" height="{height}" fill="none" stroke="#ccc"/>',
    ]
    starts = {gop["start"]: gop["boundary"] for gop in report["gops"]}
    for index, boundary in starts.items():
        colour = "#999" if boundary is None or boundary["scene_cut"] else "#d33"
        parts.append(
            f'<line x1="{x(index):.1f}" x2="{x(index):.1f}" y1="{top}" y2="{top + height + gap + 60}" '
            f'stroke="{colour}" stroke-dasharray="3,3"/>'
        )
    points = " ".join(f"{x(frame['index']):.1f},{y(frame['vmaf']):.1f}" for frame in frames)
    parts.append(f'<polyline points="{points}" fill="none" stroke="#1f5fbf" stroke-width="1.5"/>')
    base = top + height + gap + 60
    parts.append(f'<text x="4" y="{base - 52}">bytes</text>')
    for frame in frames:
        bar = 60 * frame["bytes"] / largest
        colour = "#d33" if frame["type"] == "I" else "#888"
        parts.append(
            f'<rect x="{x(frame["index"]):.1f}" y="{base - bar:.1f}" width="1.5" height="{bar:.1f}" fill="{colour}"/>'
        )
    parts.append("</svg>")
    path.write_text("\n".join(parts) + "\n")


def table(results):
    """A Markdown table of every row's numbers and grade."""
    lines = [
        "| Row | Encoder | Frames | kbit/s | VMAF mean | VMAF min | VMAF pop | Flicker pop "
        "| VMAF drop | VMAF dip | Cuts | Grade |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for row, result in results.items():
        numbers = result["summary"]
        cold = " | ".join(f"{numbers[key]:.2f}" if key in numbers else "" for key in analyze.COLD)
        lines.append(
            f"| `{row}` | {result['encoder']} | {numbers['frames']} | {numbers['kbps']:.0f} | "
            f"{numbers['vmaf_mean']:.2f} | {numbers['vmaf_min']:.2f} | {numbers['vmaf_pop']:.2f} | "
            f"{numbers['flicker_pop']:.2f} | {cold} | {numbers['excluded']} | {result['grade']} |"
        )
    return "\n".join(lines) + "\n"


def grade(results, budgets, host):
    """Grade each row against `host`'s budgets; returns the failures."""
    rows = budgets.get("hosts", {}).get(host) if host else None
    failures = []
    for row, result in results.items():
        if rows is None:
            result["grade"] = "not graded"
            continue
        if result["step"]:
            # A negative control: the clean row's budget must catch the injected step.
            clean = row.removesuffix("+step")
            if clean not in rows:
                result["grade"] = f"no budget for {clean}"
                failures.append(f"{row}: no budget for {clean} to catch the injected step")
            elif analyze.caught(result["summary"], rows[clean]):
                result["grade"] = "caught"
            else:
                result["grade"] = "missed the injected step"
                failures.append(f"{row}: the pop ceilings of {clean} missed an injected {result['step']}-code step")
            continue
        breaches = analyze.grade(result["summary"], rows.get(row))
        result["grade"] = "; ".join(breaches) if breaches else "ok"
        failures += [f"{row}: {breach}" for breach in breaches]
    if rows is not None:
        # The transcoder leaves out a rung whose encoder fails to open, so a budgeted
        # rung of a transcode that ran must be present to be graded at all.
        ran = {row.rsplit("/", 1)[0] for row in results if not row.startswith("encode/")}
        for row in rows:
            if row.rsplit("/", 1)[0] in ran and row not in results:
                failures.append(f"{row}: budgeted, but the transcoder produced no such rung")
    return failures


def prepare(clip, output):
    """Cut an open clip from its upstream source into the file the bucket holds."""
    upstream = clip.get("open", {}).get("upstream")
    if upstream is None:
        raise SystemExit(f"{clip['name']} is not an open clip with an upstream source")
    # Seeks, crops, and lossless FFV1 at fixed settings with bit-exact flags, so the
    # same upstream file reproduces the same bytes and the recorded sha256.
    run(
        "ffmpeg",
        "-v",
        "error",
        "-ss",
        upstream["start"],
        "-i",
        upstream["url"],
        "-map",
        "0:v:0",
        "-frames:v",
        clip["frames"],
        "-vf",
        f"crop={clip['width']}:{clip['height']}",
        "-c:v",
        "ffv1",
        "-level",
        "3",
        "-slices",
        "4",
        "-threads",
        "1",
        "-g",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-map_metadata",
        "-1",
        "-fflags",
        "+bitexact",
        "-flags:v",
        "+bitexact",
        "-y",
        output,
    )
    print(f"{clip['name']}: {output} sha256 {sha256(output)} ({output.stat().st_size} bytes)")


def bench(results, path):
    """Each graded row's mean and minimum VMAF and worst pop ratio, for `just gh benchmark-report video-quality`."""
    summary = {
        row: {
            "vmaf_mean": result["summary"]["vmaf_mean"],
            "vmaf_min": result["summary"]["vmaf_min"],
            "pop_ratio": max(result["summary"]["vmaf_pop"], result["summary"]["flicker_pop"]),
        }
        for row, result in results.items()
        if not result["step"]
    }
    path.mkdir(parents=True, exist_ok=True)
    # Not summary.json, which names the run directory's per-row summaries that --measure reads.
    (path / "rows.json").write_text(json.dumps({"rows": summary}, indent=2) + "\n")


def measure(summaries, host):
    """Set `host`'s budgets in budgets.json from runs' summaries, by analyze.budget's rule.

    Every graded row in the runs gets a budget; a negative-control row (`+step`) is
    graded against its clean row's and gets none. Rows the runs did not measure keep
    what they had.
    """
    nights = {}
    for path in summaries:
        runs = json.loads(path.read_text())
        if "rows" in runs:
            raise SystemExit(f"{path} is a benchmark report; --measure reads a run directory's summary.json")
        for row, result in runs.items():
            if not row.endswith("+step"):
                nights.setdefault(row, []).append(result["summary"])
    budgets = json.loads(BUDGETS.read_text())
    rows = budgets.setdefault("hosts", {}).setdefault(host, {})
    for row, measured in nights.items():
        rows[row] = analyze.budget(measured)
    budgets["hosts"][host] = dict(sorted(rows.items()))
    # Tabs, as the repository formatter writes JSON.
    BUDGETS.write_text(json.dumps(budgets, indent="\t") + "\n")
    print(f"set {len(nights)} budgets for {host} from {len(summaries)} runs")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--clips", help="comma-separated clip names; every clip by default")
    parser.add_argument("--no-private", action="store_true", help="leave out the private clips")
    parser.add_argument("--kinds", default=",".join(KINDS), help=f"comma-separated: {', '.join(KINDS)}")
    parser.add_argument("--backends", default="openh264", help="comma-separated encoder backends")
    parser.add_argument("--host", help="the budgets.json host whose budgets grade the rows")
    parser.add_argument("--enforce", action="store_true", help="fail on a breach or a row with no budget")
    parser.add_argument("--report", type=Path, help="write the benchmark summary into this directory")
    parser.add_argument("--list", action="store_true", help="print the rows and exit")
    parser.add_argument("--prepare", metavar="CLIP", help="cut an open clip from upstream into --output")
    parser.add_argument("--output", type=Path, help="where --prepare writes the clip")
    parser.add_argument("--probe", action="store_true", help="read the private bucket's probe object and exit")
    parser.add_argument(
        "--measure",
        type=Path,
        nargs="+",
        metavar="SUMMARY",
        help="set --host's budgets from these runs' summary.json files and exit",
    )
    parser.add_argument("--cache", type=Path, default=ROOT / ".tmp" / "video-quality-corpus")
    parser.add_argument("--run", type=Path, help="the run directory (run.sh passes it)")
    parser.add_argument("--tool", type=Path, help="the video-quality example (run.sh passes it)")
    args = parser.parse_args()

    if args.probe:
        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / PRIVATE_PROBE
            fetch(f"{PRIVATE_ENDPOINT}/{PRIVATE_PROBE}", path, private=True)
            print(f"read {PRIVATE_PROBE} from the private corpus ({path.stat().st_size} bytes)")
        return

    if args.measure:
        if not args.host:
            raise SystemExit("--measure sets a --host's budgets")
        measure(args.measure, args.host)
        return

    corpus = load_corpus()
    if args.prepare:
        clip = next((clip for clip in corpus if clip["name"] == args.prepare), None)
        if clip is None or args.output is None:
            raise SystemExit("--prepare needs a clip from corpus.json and --output")
        prepare(clip, args.output)
        return

    clips = corpus
    if args.clips:
        wanted = args.clips.split(",")
        unknown = set(wanted) - {clip["name"] for clip in corpus}
        if unknown:
            raise SystemExit(f"unknown clips: {', '.join(sorted(unknown))}")
        clips = [clip for clip in corpus if clip["name"] in wanted]
    if args.no_private:
        clips = [clip for clip in clips if "private" not in clip]
    kinds = args.kinds.split(",")
    if set(kinds) - set(KINDS):
        raise SystemExit(f"--kinds takes {', '.join(KINDS)}")
    planned = rows(clips, kinds, args.backends.split(","))
    if args.list:
        for row, *_ in planned:
            print(row)
        return
    if args.enforce and not args.host:
        raise SystemExit("--enforce grades against a --host's budgets")
    if args.run is None or args.tool is None:
        raise SystemExit("run through run.sh (just test video-quality), which builds the tool")

    budgets = json.loads(BUDGETS.read_text())
    if args.host and args.host not in budgets.get("hosts", {}):
        raise SystemExit(f"budgets.json has no host {args.host!r}")
    threads = min(os.cpu_count() or 1, 4)
    sources = args.run / "clips"
    sources.mkdir()
    results = {}
    for clip in clips:
        log(f"clip {clip['name']}")
        clip_path = materialize(clip, sources, args.cache)
        for row, kind, backend, _, step in [entry for entry in planned if entry[3] is clip]:
            log(f"  {row}")
            directory = args.run / "rows" / row.replace("/", "_")
            directory.mkdir(parents=True)
            if kind == "encode":
                reports = run_encode(args.tool, clip, clip_path, row, backend, step, directory, threads)
            else:
                reports = run_transcode(args.tool, clip, clip_path, row, kind, backend, directory, threads)
            for name, (report_dir, scored) in reports.items():
                if kind in ("resubscribe", "fetch"):
                    # Planned before the on-demand kinds, so its steady row has run.
                    steady = results["/".join(["transcode", *name.split("/")[1:]])]
                    scored["summary"] |= analyze.cold(scored["gops"], scored["frames"], steady["frames"])
                (report_dir / "report.json").write_text(json.dumps(scored, indent=1) + "\n")
                plot(scored, name, report_dir / "vmaf.svg")
                results[name] = scored
        clip_path.unlink()
    shutil.rmtree(sources)

    failures = grade(results, budgets, args.host)
    text = table(results)
    (args.run / "summary.md").write_text(text)
    (args.run / "summary.json").write_text(
        json.dumps({row: {"summary": r["summary"], "grade": r["grade"]} for row, r in results.items()}, indent=1) + "\n"
    )
    print(text)
    if summary_file := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary_file, "a") as stream:
            stream.write("## Video quality\n\n" + text)
    if args.report:
        bench(results, args.report)
    # The table outlives the run directory, which a passing run removes unless HARNESS_KEEP=1.
    latest = ROOT / ".tmp" / "video-quality" / "summary.md"
    latest.parent.mkdir(parents=True, exist_ok=True)
    latest.write_text(text)
    print(f"table: {latest}; per-frame reports and plots: {args.run / 'rows'} (kept on failure or HARNESS_KEEP=1)")
    if failures:
        log("\n".join(["video quality failed:", *failures]))
        if args.enforce:
            raise SystemExit(1)


if __name__ == "__main__":
    main()
