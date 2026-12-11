#!/usr/bin/env python3
"""Classify Dependabot PRs for auto-landing or writer handoff."""

import json
import os
import posixpath
import re
import subprocess
import sys
from dataclasses import dataclass
from enum import Enum

CHECK_NAME = "Request landing"
# GitHub's pulls/{number}/files endpoint caps responses at 3000 entries.
MAX_FILES = 3000
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
PR_NUMBER_RE = re.compile(r"^[1-9][0-9]*$")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")


class ClassificationError(RuntimeError):
    """Raised when PR metadata or file classification fails closed."""


class Action(Enum):
    REQUEST_LANDING = "request_landing"
    WRITER_HANDOFF = "writer_handoff"


@dataclass(frozen=True)
class Classification:
    action: Action
    workflow_paths: tuple[str, ...] = ()


def normalize_path(path: str) -> str:
    return posixpath.normpath(path.replace("\\", "/")).lstrip("/")


def is_smoke_lock(path: str) -> bool:
    return normalize_path(path) == "test/smoke/flake.lock"


def is_workflow_path(path: str) -> bool:
    normalized = normalize_path(path).lower()
    return normalized == ".github/workflows" or normalized.startswith(".github/workflows/")


def run_gh(args: list[str]) -> str:
    result = subprocess.run(["gh", *args], text=True, capture_output=True)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or f"exit {result.returncode}"
        raise ClassificationError(f"gh {' '.join(args)} failed: {detail}")
    return result.stdout


def gh_json(args: list[str]):
    raw = run_gh(args)
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ClassificationError(f"invalid JSON from gh {' '.join(args)}: {exc}") from exc


def validate_inputs(repo: str, pr_number: str, pr_head: str) -> None:
    if not REPO_RE.fullmatch(repo):
        raise ClassificationError(f"invalid REPO: {repo!r}")
    if not PR_NUMBER_RE.fullmatch(pr_number):
        raise ClassificationError(f"invalid PR_NUMBER: {pr_number!r}")
    if not SHA_RE.fullmatch(pr_head):
        raise ClassificationError(f"PR_HEAD must be a full 40-character lowercase SHA, got {pr_head!r}")


def validate_pr_metadata(pr: object, repo: str, pr_number: str, pr_head: str) -> int:
    if not isinstance(pr, dict):
        raise ClassificationError(f"PR #{pr_number} metadata is not a JSON object")
    if pr.get("state") != "open":
        raise ClassificationError(f"PR #{pr_number} is not open (state={pr.get('state')!r})")
    user = pr.get("user")
    login = user.get("login") if isinstance(user, dict) else None
    if login != "dependabot[bot]":
        raise ClassificationError(f"PR #{pr_number} author is {login!r}, expected 'dependabot[bot]'")
    head = pr.get("head")
    if not isinstance(head, dict):
        raise ClassificationError(f"PR #{pr_number} is missing head metadata")
    head_repo = head.get("repo")
    head_repo_name = head_repo.get("full_name") if isinstance(head_repo, dict) else None
    if head_repo_name != repo:
        raise ClassificationError(f"PR #{pr_number} head repo is {head_repo_name!r}, expected {repo!r}")
    actual_sha = head.get("sha")
    if actual_sha != pr_head:
        raise ClassificationError(
            f"PR #{pr_number} head moved from {pr_head} to {actual_sha!r}; refusing stale classification"
        )
    changed_files = pr.get("changed_files")
    if type(changed_files) is not int or changed_files < 1:
        raise ClassificationError(f"PR #{pr_number} reported invalid changed_files={changed_files!r}")
    if changed_files >= MAX_FILES:
        raise ClassificationError(
            f"PR #{pr_number} reports {changed_files} changed files (at or above API cap {MAX_FILES}); failing closed"
        )
    return changed_files


def flatten_pages(pages: object, pr_number: str) -> list[dict]:
    if not isinstance(pages, list) or not all(isinstance(page, list) for page in pages):
        raise ClassificationError(f"PR #{pr_number} changed-file response is not a paginated array")
    files: list[dict] = []
    for page in pages:
        for entry in page:
            if not isinstance(entry, dict):
                raise ClassificationError(f"PR #{pr_number} changed-file entry is not an object")
            filename = entry.get("filename")
            if not isinstance(filename, str) or not filename:
                raise ClassificationError(f"PR #{pr_number} changed-file entry is missing filename")
            previous = entry.get("previous_filename")
            if previous is not None and (not isinstance(previous, str) or not previous):
                raise ClassificationError(f"PR #{pr_number} changed-file entry has invalid previous_filename")
            files.append(entry)
    return files


def classify_files(files: list[dict]) -> Classification:
    paths: list[str] = []
    for entry in files:
        paths.append(entry["filename"])
        previous = entry.get("previous_filename")
        if previous is not None:
            paths.append(previous)

    if any(is_smoke_lock(path) for path in paths):
        raise ClassificationError("Use the Smoke toolchain update workflow for the coupled lock and Playwright bump")

    workflow_paths = tuple(sorted({path for path in paths if is_workflow_path(path)}))
    if workflow_paths:
        return Classification(Action.WRITER_HANDOFF, workflow_paths)
    return Classification(Action.REQUEST_LANDING)


def inspect_pr(repo: str, pr_number: str, pr_head: str) -> Classification:
    validate_inputs(repo, pr_number, pr_head)
    # Check PR metadata both before and after paginating /files so a concurrent push
    # cannot move the PR head while the file list is being read.
    expected_files = validate_pr_metadata(
        gh_json(["api", f"repos/{repo}/pulls/{pr_number}"]),
        repo,
        pr_number,
        pr_head,
    )
    pages = gh_json(["api", "--paginate", "--slurp", f"repos/{repo}/pulls/{pr_number}/files?per_page=100"])
    files = flatten_pages(pages, pr_number)
    if len(files) != expected_files:
        raise ClassificationError(
            f"PR #{pr_number} changed-file list is incomplete: got {len(files)} entries, expected {expected_files}"
        )
    after_files = validate_pr_metadata(
        gh_json(["api", f"repos/{repo}/pulls/{pr_number}"]),
        repo,
        pr_number,
        pr_head,
    )
    if after_files != expected_files:
        raise ClassificationError(
            f"PR #{pr_number} changed_files shifted from {expected_files} to {after_files} during pagination"
        )
    return classify_files(files)


def write_output(key: str, value: str) -> None:
    path = os.environ.get("GITHUB_OUTPUT")
    if path:
        with open(path, "a", encoding="utf-8") as file:
            file.write(f"{key}={value}\n")


def handoff_message(pr_number: str, pr_head: str, pr_url: str, workflow_paths: tuple[str, ...]) -> str:
    joined = ", ".join(workflow_paths)
    return (
        f"Writer handoff required: PR #{pr_number} ({pr_head}) edits workflow files ({joined}); "
        "moq-bot lacks workflows permission, so automatic landing is skipped. "
        f"After review, a maintainer can run: quest merge {pr_url} --land {pr_head}"
    )


def classify_command() -> None:
    repo = os.environ.get("REPO", "")
    pr_number = os.environ.get("PR_NUMBER", "")
    pr_head = os.environ.get("PR_HEAD", "")
    pr_url = os.environ.get("PR_URL") or f"https://github.com/{repo}/pull/{pr_number}"

    result = inspect_pr(repo, pr_number, pr_head)
    if result.action is Action.WRITER_HANDOFF:
        write_output("request_landing", "false")
        print(f"::notice::{handoff_message(pr_number, pr_head, pr_url, result.workflow_paths)}")
        return
    write_output("request_landing", "true")
    print("Update can request landing")


def recover_handoff_command() -> None:
    repo = os.environ.get("REPO", "")
    pr_number = os.environ.get("PR_NUMBER", "")
    pr_head = os.environ.get("PR_HEAD", "")
    pr_url = f"https://github.com/{repo}/pull/{pr_number}"

    result = inspect_pr(repo, pr_number, pr_head)
    if result.action is not Action.WRITER_HANDOFF:
        raise ClassificationError(
            f"PR #{pr_number} ({pr_head}) does not edit .github/workflows/; refusing to post a writer handoff check"
        )
    summary = handoff_message(pr_number, pr_head, pr_url, result.workflow_paths)
    run_gh(
        [
            "api",
            f"repos/{repo}/check-runs",
            "-f",
            f"name={CHECK_NAME}",
            "-f",
            f"head_sha={pr_head}",
            "-f",
            "status=completed",
            "-f",
            "conclusion=success",
            "-f",
            f"output[title]={CHECK_NAME}",
            "-f",
            f"output[summary]={summary}",
            "--silent",
        ]
    )
    print(f"::notice::{summary}")


def main() -> int:
    commands = {
        "classify": classify_command,
        "recover-handoff": recover_handoff_command,
    }
    if len(sys.argv) != 2 or sys.argv[1] not in commands:
        print("usage: dependabot.py classify|recover-handoff", file=sys.stderr)
        return 2
    try:
        commands[sys.argv[1]]()
    except ClassificationError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
