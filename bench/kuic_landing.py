"""Publish a main landing's measured kuic increases and enforce only its control bounds."""

import argparse
import json
import os
import re
import subprocess
from functools import cache
from pathlib import Path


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
                if not item["user"] or item.get("state") in ("DISMISSED", "PENDING"):
                    continue
                for line in (item["body"] or "").splitlines():
                    match = re.fullmatch(r"kuic-accept: (\S+) \+([0-9]+)", line)
                    if match and writer(item["user"]["login"]):
                        name, delta = match.groups()
                        limits[name] = max(limits.get(name, 0), int(delta))
    return limits


def judge(report, limits):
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
        lines.append(f"- `{name}` {row['base']} → {row['head']} ({delta:+}) · {verdict}")
    for title, changes in report["functions"]:
        lines.extend(["", f"#### {title}", ""])
        lines.extend(f"- {delta:+} `{name}`" for delta, name in changes)
    return result, lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("--dry-run", action="store_true", help="print without reading or writing GitHub")
    args = parser.parse_args()
    sha, parent, subject = subprocess.check_output(["git", "log", "-1", "--format=%H%n%P%n%s"], text=True).splitlines()
    match = re.search(r"\(#([0-9]+)\)$", subject)
    pr = match[1] if match else None
    report = json.loads(args.report.read_text()) if args.report.exists() else None
    if report and (report["head"], report["base"]) == (sha, parent.split()[0]):
        needs_review = any(row["miss"] for row in report["rows"])
        limits = allowances(pr) if pr and needs_review and not args.dry_run else {}
        result, lines = judge(report, limits)
    else:
        result, lines = "failed", ["The count failed. See the run log."]
    repo = os.getenv("GITHUB_REPOSITORY", "moq-dev/moq")
    run = f"https://github.com/{repo}/actions/runs/{os.getenv('GITHUB_RUN_ID')}"
    landing = f"PR #{pr}" if pr else "Direct push"
    body = "\n".join(
        [
            f"<!-- kuic-landing {sha} {result} -->",
            f"### kuic [landing count]({run}) · {result}",
            f"{landing} · `{sha}` against `{parent.split()[0]}`",
            "",
            *(lines or ["No row rose or missed its bound."]),
            "",
            "(Written by GPT 6.3 Astra with medium effort)",
        ]
    )
    print(body)
    if not args.dry_run:
        with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as summary:
            print(body, file=summary)
        if pr:
            post(f"issues/{pr}/comments", body)
        if result in ("failed", "regression"):
            subprocess.run(
                ["gh", "issue", "create", "--title", f"quest/0: kuic landing {result}", "--body", body], check=True
            )
    return result in ("failed", "regression")


if __name__ == "__main__":
    raise SystemExit(int(main()))
