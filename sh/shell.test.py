#!/usr/bin/env python3
"""Exercise shell discovery and formatting with a Windows-sized command line."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SHELL = Path(__file__).resolve().with_name("shell.sh")


class ShellTests(unittest.TestCase):
    def test_batches(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            # Reject oversized invocations even on hosts with a larger argument limit.
            wrapper = repo / ".git/shfmt"
            wrapper.write_text(
                '#!/usr/bin/env bash\nargs="$*"\n'
                "[[ ${!#} != -- && ${#args} -lt 32767 ]] || exit 1\n"
                'PATH="$ORIGINAL_PATH" exec shfmt "$@"\n'
            )
            wrapper.chmod(0o755)
            env = dict(os.environ, PATH=f"{repo}/.git:{os.environ['PATH']}", ORIGINAL_PATH=os.environ["PATH"])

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


if __name__ == "__main__":
    unittest.main()
