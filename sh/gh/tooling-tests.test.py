#!/usr/bin/env python3
"""Check which tooling tests sh/gh/tooling-tests.py picks for a diff."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("tooling-tests.py")

FILES = {
    "sh/gh/ffi.py": "",
    "sh/gh/ffi.test.py": "",
    "sh/gh/ffi.test.ts": "",
    "sh/rs/reads.sh": "",
    "sh/rs/select.sh": "",
    "sh/rs/select.test.py": "import parallel_tests\nrun('sh/rs/reads.sh')\n",
    "sh/parallel_tests.py": "",
    "sh/text.test.py": "",
    "sh/orphan.sh": "",
    "test/smoke/clients/docker/moq": "#!/bin/sh\n",
    "test/smoke/runner.test.py": "IMAGE = 'clients/docker/moq'\n",
    "packaging/moq-cli/nfpm.yaml": "",
}
TESTS = [
    "sh/gh/ffi.test.py",
    "sh/gh/ffi.test.ts",
    "sh/rs/select.test.py",
    "sh/text.test.py",
    "test/smoke/runner.test.py",
]


class ToolingTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for path, text in FILES.items():
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_text(text)

    def pick(self, *changed):
        listed = self.root / "changed"
        listed.write_text("".join(f"{path}\n" for path in changed))
        result = subprocess.run(
            [sys.executable, SCRIPT, str(listed), *TESTS],
            cwd=self.root,
            text=True,
            capture_output=True,
            check=True,
        )
        return result.stdout.split()

    def test_a_changed_test_runs_alone(self):
        self.assertEqual(self.pick("sh/text.test.py"), ["sh/text.test.py"])

    def test_a_script_runs_its_sibling_tests_in_every_language(self):
        self.assertEqual(self.pick("sh/gh/ffi.py"), ["sh/gh/ffi.test.py", "sh/gh/ffi.test.ts"])

    def test_a_script_runs_the_tests_naming_or_importing_it(self):
        self.assertEqual(self.pick("sh/rs/reads.sh"), ["sh/rs/select.test.py"])
        self.assertEqual(self.pick("sh/parallel_tests.py"), ["sh/rs/select.test.py"])
        # A deleted script still runs the tests that name it.
        (self.root / "sh/rs/reads.sh").unlink()
        self.assertEqual(self.pick("sh/rs/reads.sh"), ["sh/rs/select.test.py"])

    def test_an_extensionless_script_is_found_by_its_shebang(self):
        self.assertEqual(self.pick("test/smoke/clients/docker/moq"), ["test/smoke/runner.test.py"])

    def test_anything_no_test_names_runs_every_test(self):
        for changed in (
            ["sh/orphan.sh"],
            ["packaging/moq-cli/nfpm.yaml"],
            ["Cargo.lock"],
            ["sh/text.test.py", "flake.lock"],
        ):
            with self.subTest(changed=changed):
                self.assertEqual(self.pick(*changed), TESTS)

    def test_all_runs_every_test(self):
        result = subprocess.run(
            [sys.executable, SCRIPT, "--all", *TESTS], cwd=self.root, text=True, capture_output=True, check=True
        )
        self.assertEqual(result.stdout.split(), TESTS)


if __name__ == "__main__":
    unittest.main()
