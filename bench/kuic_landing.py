"""Publish a main landing's measured kuic increases and enforce only its control bounds."""

import argparse
import json
import os
import re
import subprocess
from functools import cache
from pathlib import Path

# Landings that can move kuic's counts, as Git pathspecs. The workflow's push trigger lists the same paths.
PATHS = (
    "rs/kuic/**",
    "rs/kio/**",
    "rs/kongest/**",
    "rs/moq-crypto/**",
    "rs/workspace-hack/**",
    "Cargo.lock",
    "Cargo.toml",
    "rust-toolchain.toml",
    ".cargo/config.toml",
    "flake.lock",
    "flake.nix",
    "sh/rs/instructions.*",
    "bench/kuic.*",
)


def api(path, *args):
    repo = os.environ["GITHUB_REPOSITORY"]
    return subprocess.check_output(["gh", "api", f"repos/{repo}/{path}", *args], text=True)


def post(path, body):
    subprocess.run(
        [
            "gh",
            "api",
            f"repos/{os.getenv('GITHUB_REPOSITORY', 'moq-dev/moq')}/{path}",
            "-X",
            "POST",
            "-f",
            f"body={body}",
        ],
        check=True,
    )


@cache
def writer(login):
    result = json.loads(api(f"collaborators/{login}/permission"))
    return result["user"]["permissions"]["push"]


def allowances(pr):
    limits = {}
    for path in (f"issues/{pr}/comments", f"pulls/{pr}/reviews", f"pulls/{pr}/comments"):
        pages = json.loads(api(path, "--paginate", "--slurp"))
        for page in pages:
            for item in page:
                # A bot's comment quotes measured names, so only a person's can accept a row.
                if not item["user"] or item["user"]["type"] != "User" or item.get("state") in ("DISMISSED", "PENDING"):
                    continue
                for line in (item["body"] or "").splitlines():
                    match = re.fullmatch(r"kuic-accept: (\S+) \+([0-9]+)", line)
                    if match and writer(item["user"]["login"]):
                        name, delta = match.groups()
                        limits[name] = max(limits.get(name, 0), int(delta))
    return limits


def inert(name):
    """A measured name that cannot break out of its line or code span in the comment."""
    return re.sub(r"[\s`]+", " ", name).strip()


def load(path, sha, parent):
    """The self-hosted count of `sha` against `parent`, or None when it is missing, malformed, or of another commit."""
    try:
        report = json.loads(path.read_text())
        if (report["head"], report["base"]) != (sha, parent):
            return None
        return {
            "rows": [
                {
                    "name": inert(row["name"]),
                    "base": int(row["base"]),
                    "head": int(row["head"]),
                    "miss": bool(row["miss"]),
                }
                for row in report["rows"]
            ],
            "functions": [
                (inert(title), [(int(delta), inert(name)) for delta, name in changes])
                for title, changes in report["functions"]
            ],
        }
    except (OSError, ValueError, KeyError, TypeError, OverflowError):
        return None


def affected(before, head):
    """The first-parent commits of a push that can move kuic's counts, oldest first."""
    revisions = ["git", "rev-list", "--first-parent", "--reverse", f"{before}..{head}", "--"]
    return subprocess.check_output([*revisions, *(f":(glob){path}" for path in PATHS)], text=True)


def judge(report, limits):
    misses = []
    lines = []
    result = "passed"
    for row in report["rows"]:
        name = row["name"]
        delta = row["head"] - row["base"]
        verdict = "reported"
        if row["miss"]:
            if 0 < delta <= limits.get(name, 0):
                verdict = "accepted"
                if result == "passed":
                    result = "accepted"
            else:
                verdict = "control moved"
                result = "regression"
        target = misses if verdict == "control moved" else lines
        target.append(f"- `{name}` {row['base']} → {row['head']} ({delta:+}) · {verdict}")
    for title, changes in report["functions"]:
        misses.extend(["", f"#### {title}", ""])
        misses.extend(f"- {delta:+} `{name}`" for delta, name in changes)
    if misses and lines:
        misses.extend(["", "#### Other rows", ""])
    return result, misses + lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    push = commands.add_parser("affected", help="list a push's commits that can move kuic's counts")
    push.add_argument("before")
    push.add_argument("head", nargs="?", default="HEAD")
    landing = commands.add_parser("report", help="judge one landing's count and post it on its PR")
    landing.add_argument("report", type=Path)
    landing.add_argument("--commit", default="HEAD", help="the landing the count measured")
    landing.add_argument("--quest-report", type=Path, help="write the push head's Quest landing artifact")
    landing.add_argument("--dry-run", action="store_true", help="print without reading or writing GitHub")
    args = parser.parse_args()
    if args.command == "affected":
        print(affected(args.before, args.head), end="")
        return False
    return publish(args)


def publish(args):
    log = ["git", "log", "-1", "--format=%H%n%P%n%s", args.commit, "--"]
    sha, parent, subject = subprocess.check_output(log, text=True).splitlines()
    match = re.search(r"\(#([0-9]+)\)$", subject)
    pr = match[1] if match else None
    report = load(args.report, sha, parent.split()[0])
    if report:
        needs_review = any(row["miss"] for row in report["rows"])
        limits = allowances(pr) if pr and needs_review and not args.dry_run else {}
        result, lines = judge(report, limits)
    else:
        result, lines = "failed", ["The count failed. See the run log."]
    if args.quest_report:
        # Quest's v1 LandingReport allows 100 nonempty details of 1000 characters each.
        # Put missed controls first. The PR comment retains the complete breakdown.
        artifact = {
            "version": 1,
            "sha": sha,
            "pull": int(pr) if pr else None,
            "outcome": {"passed": "pass", "failed": "measurement_failure"}.get(result, result),
            "details": [line[:1000] for line in lines if line][:100],
        }
        args.quest_report.write_text(json.dumps(artifact))
    repo = os.getenv("GITHUB_REPOSITORY", "moq-dev/moq")
    run = f"https://github.com/{repo}/actions/runs/{os.getenv('GITHUB_RUN_ID')}"
    landed = f"PR #{pr}" if pr else "Direct push"
    body = "\n".join(
        [
            f"<!-- kuic-landing {sha} {result} -->",
            f"### kuic [landing count]({run}) · {result}",
            f"{landed} · `{sha}` against `{parent.split()[0]}`",
            "",
            *(lines or ["No row rose or missed its bound."]),
            "",
        ]
    )
    print(body)
    if not args.dry_run:
        with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as summary:
            print(body, file=summary)
        if pr:
            post(f"issues/{pr}/comments", body)
    return result in ("failed", "regression")


if __name__ == "__main__":
    raise SystemExit(int(main()))
