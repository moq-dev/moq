"""Verify sh/notices.py finds license files, fails on missing text, and keeps notices that matter."""

import importlib.util
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("notices", ROOT / "sh/notices.py")
notices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(notices)

MIT = "Copyright (c) 2018 Someone Else\n\nPermission is hereby granted, free of charge...\n"


class NoticesTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.dir = Path(self.temp.name)

    def write(self, path, text="text\n"):
        path = self.dir / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def run_notices(self, crates, workspace=()):
        """notices() over fake crates: (name, version, license, files) each."""
        packages = {}
        for name, version, license, files in crates:
            for path, text in files.items():
                self.write(f"{name}/{path}", text)
            self.write(f"{name}/Cargo.toml")
            packages[(name, version)] = [
                {
                    "id": name,
                    "manifest_path": str(self.dir / name / "Cargo.toml"),
                    "license": license,
                    "license_file": None,
                }
            ]
        linked, notices.linked = notices.linked, lambda _: set(packages)
        self.addCleanup(setattr, notices, "linked", linked)
        return notices.notices("moq-ffi", packages, set(workspace), set())

    def test_license_names_skip_source_and_fixtures(self):
        keep = ["LICENSE-MIT", "LICENSE.libva", "COPYING", "NOTICE", "src/gcc/PATENTS", "license.txt"]
        for path in keep + ["src/copying.rs", "src/licensee.rs", "tests/LICENSE", "README.md"]:
            self.write(path)
        found = sorted(str(p.relative_to(self.dir)) for p in notices.license_files(self.dir))
        self.assertEqual(found, sorted(keep))

    def test_canonical_choice_needs_a_flat_choice(self):
        cases = {
            "MIT OR Apache-2.0": "Apache-2.0",
            "MIT/Apache-2.0": "Apache-2.0",
            "MPL-2.0": "MPL-2.0",
            "MIT": None,
            "BSD-3-Clause": None,
            "(MIT OR Apache-2.0) AND IJG": None,
            "Apache-2.0 WITH LLVM-exception": None,
        }
        for expression, expected in cases.items():
            with self.subTest(expression=expression):
                self.assertEqual(notices.canonical_choice(expression), expected)

    def test_canonical_apache_keeps_a_filled_appendix(self):
        apache = (ROOT / "LICENSE-APACHE").read_text()
        self.assertTrue(notices.canonical_apache(apache))
        self.assertTrue(notices.canonical_apache(" \n".join(apache.split(" "))))
        filled = apache.replace("[yyyy]", "2017").replace("[name of copyright owner]", "Someone")
        self.assertNotEqual(filled, apache)
        self.assertFalse(notices.canonical_apache(filled))
        self.assertFalse(notices.canonical_apache(MIT))

    def test_missing_text_fails(self):
        _, missing = self.run_notices([("bare", "1.0.0", "MIT", {})])
        self.assertEqual(missing, ["bare 1.0.0 (MIT)"])

    def test_holder_free_license_stands_in(self):
        text, missing = self.run_notices([("bare", "1.0.0", "MIT OR Apache-2.0", {})])
        self.assertEqual(missing, [])
        self.assertIn("Apache License", text)

    def test_workspace_crate_keeps_only_a_distinct_license(self):
        ours = (ROOT / "LICENSE-MIT").read_text()
        text, missing = self.run_notices(
            [
                ("fork", "0.1.0", "MIT", {"LICENSE-MIT": MIT, "LICENSE-APACHE": (ROOT / "LICENSE-APACHE").read_text()}),
                ("plain", "0.1.0", "MIT", {"LICENSE-MIT": ours}),
            ],
            workspace=("fork", "plain"),
        )
        self.assertEqual(missing, [])
        self.assertIn("Someone Else", text)
        self.assertNotIn("plain", text)
        self.assertNotIn("Apache License", text)

    def test_committed_notices_carry_required_texts(self):
        required = {
            "Independent JPEG Group": ["moq-ffi", "libmoq", "moq-cli", "moq-boy"],
            "Xiph.Org": ["moq-ffi", "libmoq", "moq-cli", "moq-boy"],
            "The WebRTC project authors": list(notices.ARTIFACTS),
            "The quinn Developers": list(notices.ARTIFACTS),
            "Cisco Systems": ["moq-ffi", "libmoq", "moq-cli", "moq-boy"],
        }
        for needle, crates in required.items():
            for crate in crates:
                with self.subTest(needle=needle, crate=crate):
                    self.assertIn(needle, (ROOT / f"notices/{crate}.txt").read_text())


if __name__ == "__main__":
    unittest.main()
