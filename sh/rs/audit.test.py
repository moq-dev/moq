"""Every tracked Cargo.lock is audited, including when an earlier audit fails."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ROOT_AUDIT = "deny check --show-stats"
STANDALONE = ["bench/sim", "demo/new workspace"]


def advisories(project):
    return f"deny --manifest-path {project}/Cargo.toml --locked check advisories"


class Audit(unittest.TestCase):
    def run_audit(self, *failing):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory) / "repo"
            for project in (".", *STANDALONE, "untracked"):
                (repo / project).mkdir(parents=True, exist_ok=True)
                (repo / project / "Cargo.lock").touch()
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            tracked = ["Cargo.lock", *(f"{project}/Cargo.lock" for project in STANDALONE)]
            subprocess.run(["git", "add", "-f", *tracked], cwd=repo, check=True)
            tools = Path(directory) / "bin"
            tools.mkdir()
            cargo = tools / "cargo"
            cargo.write_text(
                """#!/bin/sh
printf '%s\\n' "$*" >> "$AUDIT_LOG"
! printf '%s\\n' "$AUDIT_FAIL" | grep -qxF -- "$*"
"""
            )
            cargo.chmod(0o755)
            log = Path(directory) / "audits"
            result = subprocess.run(
                ["bash", str(ROOT / "sh/rs/audit.sh")],
                cwd=repo,
                env={
                    **os.environ,
                    "PATH": f"{tools}:{os.environ['PATH']}",
                    "AUDIT_LOG": str(log),
                    "AUDIT_FAIL": "\n".join(failing),
                },
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                log.read_text().splitlines(),
                [ROOT_AUDIT, *(advisories(project) for project in STANDALONE)],
                result.stderr,
            )
            self.assertEqual(result.returncode, 1 if failing else 0, result.stderr)
            return result.stderr.splitlines()

    def test_success(self):
        self.assertEqual(self.run_audit(), [])

    def test_root_failure(self):
        self.assertEqual(self.run_audit(ROOT_AUDIT), ["Audit failed: Cargo.lock"])

    def test_reports_every_failure(self):
        self.assertEqual(
            self.run_audit(*(advisories(project) for project in STANDALONE)),
            [f"Audit failed: {project}/Cargo.lock" for project in STANDALONE],
        )


if __name__ == "__main__":
    unittest.main()
