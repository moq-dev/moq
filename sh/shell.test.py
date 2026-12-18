#!/usr/bin/env python3
"""Exercise shell discovery and formatting with a Windows-sized command line."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SHELL = Path(__file__).resolve().with_name("shell.sh")


class ShellTests(unittest.TestCase):
    def setup_repo(self, repo, version):
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
        # Reject oversized invocations even on hosts with a larger argument limit.
        wrapper = repo / ".git/shfmt"
        wrapper.write_text(
            '#!/usr/bin/env bash\nargs="$*"\n'
            "[[ ${!#} != -- && ${#args} -lt 32767 ]] || exit 1\n"
            'if [[ $1 == --version ]]; then echo "$TEST_VERSION"; exit; fi\n'
            'exec "$REAL_SHFMT" "$@"\n',
            newline="\n",
        )
        wrapper.chmod(0o755)
        return dict(
            os.environ,
            PATH=f"{repo}/.git{os.pathsep}{os.environ['PATH']}",
            REAL_SHFMT=Path(shutil.which("shfmt")).as_posix(),
            TEST_VERSION=version,
            CI_STRICT="",
        )

    def test_batches(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            env = self.setup_repo(repo, "3.14.1")

            def run(action):
                subprocess.run(["bash", SHELL, action], cwd=repo, env=env, check=True)

            run("check")
            scripts = [repo / f"{i} {'x' * 170}.sh" for i in range(200)]
            for script in scripts:
                script.write_text("#!/bin/bash\necho   ok\n")
            run("fix")
            for script in scripts:
                self.assertEqual(script.read_text(), "#!/bin/bash\necho ok\n")
            run("check")

    def test_version_mismatch(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            env = self.setup_repo(repo, "v0.0.0")

            def run(action):
                return subprocess.run(["bash", SHELL, action], cwd=repo, env=env, capture_output=True, text=True)

            script = repo / "script"
            original = "#!/bin/bash\necho   ok\n"
            script.write_text(original, newline="\n")
            for action in ("check", "fix"):
                result = run(action)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("skipping", result.stderr)
                self.assertEqual(script.read_text(), original)

            script.write_text("#!/bin/bash\necho $1\n", newline="\n")
            result = run("check")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("SC2086", result.stdout)

            env["CI_STRICT"] = "1"
            for action in ("check", "fix"):
                result = run(action)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("v0.0.0", result.stderr)


if __name__ == "__main__":
    unittest.main()
