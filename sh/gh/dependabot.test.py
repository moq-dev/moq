#!/usr/bin/env python3
"""Tests for sh/gh/dependabot.py PR classification and handoff recovery."""

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("dependabot.py")
HEAD_SHA = "a" * 40
OTHER_SHA = "b" * 40
REPO = "moq-dev/moq"


def pr_payload(
    *,
    state="open",
    login="dependabot[bot]",
    head_repo=REPO,
    head_sha=HEAD_SHA,
    changed_files=1,
):
    return {
        "state": state,
        "user": {"login": login},
        "head": {
            "sha": head_sha,
            "repo": None if head_repo is None else {"full_name": head_repo},
        },
        "changed_files": changed_files,
    }


STUB_GH = """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

fixture = json.loads(Path(os.environ["GH_FIXTURE"]).read_text())
log = Path(os.environ["GH_LOG"])
with log.open("a", encoding="utf-8") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")

args = sys.argv[1:]
if args == ["api", f"repos/{fixture['repo']}/pulls/{fixture['pr']}"]:
    state_file = Path(os.environ["GH_STATE"])
    idx = int(state_file.read_text()) if state_file.exists() else 0
    state_file.write_text(str(idx + 1))
    responses = fixture["pr_responses"]
    resp = responses[min(idx, len(responses) - 1)]
    if resp == "__FAIL__":
        print("simulated gh failure", file=sys.stderr)
        sys.exit(1)
    print(json.dumps(resp))
    sys.exit(0)

if args == ["api", "--paginate", "--slurp", f"repos/{fixture['repo']}/pulls/{fixture['pr']}/files?per_page=100"]:
    resp = fixture["files_response"]
    if resp == "__FAIL__":
        print("simulated pagination failure", file=sys.stderr)
        sys.exit(1)
    print(json.dumps(resp))
    sys.exit(0)

if len(args) >= 2 and args[0] == "api" and args[1] == f"repos/{fixture['repo']}/check-runs":
    if fixture.get("fail_check_run"):
        print("simulated check-run failure", file=sys.stderr)
        sys.exit(1)
    sys.exit(0)

print(f"unexpected gh args: {args}", file=sys.stderr)
sys.exit(1)
"""


class DependabotTest(unittest.TestCase):
    def run_cli(
        self,
        command,
        *,
        pr_responses,
        files_response,
        pr_number="11182",
        pr_head=HEAD_SHA,
        repo=REPO,
        fail_check_run=False,
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            stub = root / "gh"
            stub.write_text(STUB_GH, encoding="utf-8")
            stub.chmod(stub.stat().st_mode | stat.S_IXUSR)

            fixture = root / "fixture.json"
            fixture.write_text(
                json.dumps(
                    {
                        "repo": repo,
                        "pr": pr_number,
                        "pr_responses": pr_responses,
                        "files_response": files_response,
                        "fail_check_run": fail_check_run,
                    }
                ),
                encoding="utf-8",
            )
            log = root / "gh.log"
            state = root / "state.txt"
            gh_output = root / "github_output.txt"

            env = os.environ.copy()
            env.update(
                {
                    "PATH": f"{root}:{env.get('PATH', '')}",
                    "GH_FIXTURE": str(fixture),
                    "GH_LOG": str(log),
                    "GH_STATE": str(state),
                    "GITHUB_OUTPUT": str(gh_output),
                    "REPO": repo,
                    "PR_NUMBER": pr_number,
                    "PR_HEAD": pr_head,
                    "PR_URL": f"https://github.com/{repo}/pull/{pr_number}",
                }
            )
            proc = subprocess.run(
                [sys.executable, str(SCRIPT), command],
                env=env,
                text=True,
                capture_output=True,
            )
            calls = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()] if log.exists() else []
            output_text = gh_output.read_text(encoding="utf-8") if gh_output.exists() else ""
            return proc, output_text, calls

    def test_normal_multipage_pr_requests_landing(self):
        pages = [
            [{"filename": "Cargo.lock"}, {"filename": ".github/actions/just/action.yml"}],
            [{"filename": "bun.lock"}],
        ]
        pr = pr_payload(changed_files=3)
        proc, out, _ = self.run_cli("classify", pr_responses=[pr, pr], files_response=pages)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(out.strip(), "request_landing=true")
        self.assertIn("Update can request landing", proc.stdout)

    def test_workflow_edit_skips_landing_with_handoff_notice(self):
        pages = [
            [
                {"filename": ".github/actions/just/action.yml"},
                {"filename": ".github/workflows/smoke.yml"},
            ]
        ]
        pr = pr_payload(changed_files=2)
        proc, out, _ = self.run_cli("classify", pr_responses=[pr, pr], files_response=pages)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(out.strip(), "request_landing=false")
        self.assertIn("::notice::Writer handoff required:", proc.stdout)
        self.assertIn(".github/workflows/smoke.yml", proc.stdout)
        self.assertIn(f"quest merge https://github.com/{REPO}/pull/11182 --land {HEAD_SHA}", proc.stdout)

    def test_workflow_rename_covers_both_previous_and_current_paths(self):
        cases = [
            (
                "renamed out of workflows",
                {"filename": "docs/old.yml", "previous_filename": ".github/workflows/old.yml"},
            ),
            (
                "renamed into workflows",
                {"filename": ".github/workflows/new.yml", "previous_filename": "docs/new.yml"},
            ),
            ("case variant", {"filename": ".GitHub/Workflows/Mixed.yml"}),
            ("dot-slash prefix", {"filename": "./.github/workflows/ci.yml"}),
            ("workflows dir entry", {"filename": ".github/workflows"}),
        ]
        for label, entry in cases:
            with self.subTest(label=label):
                pr = pr_payload(changed_files=1)
                proc, out, _ = self.run_cli("classify", pr_responses=[pr, pr], files_response=[[entry]])
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(out.strip(), "request_landing=false")
                self.assertIn("::notice::Writer handoff required:", proc.stdout)

    def test_smoke_lock_fails_even_when_renamed_or_combined_with_workflow(self):
        cases = [
            [{"filename": "test/smoke/flake.lock"}],
            [{"filename": "test/smoke/renamed.lock", "previous_filename": "test/smoke/flake.lock"}],
            [{"filename": ".github/workflows/smoke.yml"}, {"filename": "test/smoke/flake.lock"}],
        ]
        for entries in cases:
            with self.subTest(entries=entries):
                pr = pr_payload(changed_files=len(entries))
                proc, out, _ = self.run_cli("classify", pr_responses=[pr, pr], files_response=[entries])
                self.assertEqual(proc.returncode, 1)
                self.assertEqual(out, "")
                self.assertIn("Smoke toolchain update workflow", proc.stderr)

    def test_fails_closed_on_stale_head_before_or_after_pagination(self):
        before_stale = [pr_payload(head_sha=OTHER_SHA, changed_files=1)]
        proc, out, _ = self.run_cli(
            "classify",
            pr_responses=before_stale,
            files_response=[[{"filename": "Cargo.lock"}]],
        )
        self.assertEqual(proc.returncode, 1)
        self.assertEqual(out, "")
        self.assertIn("head moved", proc.stderr)

        after_stale = [pr_payload(head_sha=HEAD_SHA, changed_files=1), pr_payload(head_sha=OTHER_SHA, changed_files=1)]
        proc, out, _ = self.run_cli(
            "classify",
            pr_responses=after_stale,
            files_response=[[{"filename": "Cargo.lock"}]],
        )
        self.assertEqual(proc.returncode, 1)
        self.assertEqual(out, "")
        self.assertIn("head moved", proc.stderr)

    def test_fails_closed_on_incomplete_or_capped_file_lists(self):
        cases = [
            (
                "truncated page",
                [pr_payload(changed_files=3), pr_payload(changed_files=3)],
                [[{"filename": "a"}, {"filename": "b"}]],
            ),
            (
                "extra entries",
                [pr_payload(changed_files=1), pr_payload(changed_files=1)],
                [[{"filename": "a"}, {"filename": "b"}]],
            ),
            ("zero changed files", [pr_payload(changed_files=0)], [[]]),
            ("at API cap 3000", [pr_payload(changed_files=3000)], [[]]),
            (
                "count shifted during pagination",
                [pr_payload(changed_files=1), pr_payload(changed_files=2)],
                [[{"filename": "a"}]],
            ),
            ("malformed non-array pages", [pr_payload(changed_files=1)], {"message": "error"}),
            ("missing filename", [pr_payload(changed_files=1)], [[{"status": "modified"}]]),
            ("pagination command failed", [pr_payload(changed_files=1)], "__FAIL__"),
        ]
        for label, pr_responses, files_response in cases:
            with self.subTest(label=label):
                proc, out, _ = self.run_cli("classify", pr_responses=pr_responses, files_response=files_response)
                self.assertEqual(proc.returncode, 1)
                self.assertEqual(out, "")

    def test_fails_closed_on_non_dependabot_fork_closed_or_bad_inputs(self):
        cases = [
            ("closed PR", {"pr_responses": [pr_payload(state="closed")]}),
            ("other author", {"pr_responses": [pr_payload(login="someone")]}),
            ("fork repo", {"pr_responses": [pr_payload(head_repo="fork/moq")]}),
            ("deleted head repo", {"pr_responses": [pr_payload(head_repo=None)]}),
            ("bad sha", {"pr_head": "not-a-sha", "pr_responses": [pr_payload()]}),
            ("bad pr number", {"pr_number": "abc", "pr_responses": [pr_payload()]}),
            ("bad repo", {"repo": "invalid", "pr_responses": [pr_payload()]}),
        ]
        for label, kwargs in cases:
            with self.subTest(label=label):
                proc, out, _ = self.run_cli(
                    "classify",
                    files_response=[[{"filename": "Cargo.lock"}]],
                    **kwargs,
                )
                self.assertEqual(proc.returncode, 1)
                self.assertEqual(out, "")

    def test_recover_handoff_posts_request_landing_check_for_workflow_pr(self):
        pr = pr_payload(changed_files=2)
        pages = [[{"filename": ".github/workflows/oss-scanner.yml"}, {"filename": ".github/actions/just/action.yml"}]]
        proc, _, calls = self.run_cli("recover-handoff", pr_responses=[pr, pr], files_response=pages)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        post = calls[-1]
        self.assertEqual(post[:2], ["api", f"repos/{REPO}/check-runs"])
        self.assertIn("name=Request landing", post)
        self.assertIn(f"head_sha={HEAD_SHA}", post)
        self.assertIn("status=completed", post)
        self.assertIn("conclusion=success", post)
        self.assertTrue(any(arg.startswith("output[summary]=Writer handoff required:") for arg in post))

    def test_recover_handoff_refuses_non_workflow_or_smoke_lock_pr(self):
        for entries in (
            [{"filename": "Cargo.lock"}],
            [{"filename": ".github/workflows/smoke.yml"}, {"filename": "test/smoke/flake.lock"}],
        ):
            with self.subTest(entries=entries):
                pr = pr_payload(changed_files=len(entries))
                proc, _, calls = self.run_cli("recover-handoff", pr_responses=[pr, pr], files_response=[entries])
                self.assertEqual(proc.returncode, 1)
                self.assertFalse(any("check-runs" in call for call in calls))


if __name__ == "__main__":
    unittest.main()
