"""Verify sh/notices.sh keeps each crate's copyright lines and fails on what it cannot ship."""

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class NoticesTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.dir = Path(self.temp.name)

    def run_notices(self, *args, root=ROOT):
        return subprocess.run(
            # On PATH: Windows' CreateProcess finds System32's WSL bash.exe first.
            [shutil.which("bash"), root / "sh/notices.sh", *args],
            capture_output=True,
            encoding="utf-8",
            check=False,
        )

    def generate(self, *args, root=ROOT):
        output = self.dir / "notices"
        result = self.run_notices("generate", *args, "--output", output, root=root)
        self.assertEqual(result.returncode, 0, result.stderr)
        return output.read_text(encoding="utf-8")

    def root(self, about, script=None):
        """A checkout of this workspace whose about.toml is `about` and sh/notices.sh `script`."""
        root = self.dir / "root"
        (root / "sh").mkdir(parents=True)
        script = script or (ROOT / "sh/notices.sh").read_text(encoding="utf-8")
        (root / "sh/notices.sh").write_text(script, encoding="utf-8")
        (root / "about.toml").write_text(about, encoding="utf-8")
        for name in ("Cargo.toml", "Cargo.lock", "rs", "notices", "LICENSE-APACHE"):
            os.symlink(ROOT / name, root / name)
        return root

    def about(self):
        return (ROOT / "about.toml").read_text(encoding="utf-8")

    def without_clarification(self, about, crate):
        return re.sub(rf"\n\[{re.escape(crate)}\.clarify\]\n.*?\n\]\n", "\n", about, flags=re.DOTALL)

    def test_relay_keeps_copyright_lines(self):
        text = self.generate("--crate", "moq-relay", "--features", "jemalloc", "--target", "x86_64-unknown-linux-gnu")
        for line in (
            # Crates' own MIT texts.
            "Copyright (c) 2018 Carl Lerche",
            "Copyright (c) 2014-2026 Sean McArthur",
            "Copyright (c) Tokio Contributors",
            # Clarified: a source file's own license, vendored code, and a vendored text.
            "Copyright (c) 2010-2011 Dmitry Vyukov",
            "Copyright 2022 Rafael Fernández López.",
            "Copyright 2023 Daniel McCarney.",
            "Copyright (C) 2002-present Jason Evans",
            "Copyright (c) 2011, The WebRTC project authors.",
            "Copyright (c) 2025 Jeff Dickey",
            # libm's ported FreeBSD, Sun, and CORE-MATH headers.
            "Copyright (c) 2005 David Schultz",
            "Copyright (C) 1993 by Sun Microsystems, Inc.",
            "Copyright (C) 2004 by Sun Microsystems, Inc.",
            "Copyright (c) 2021-2022 Alexei Sibidanov.",
        ):
            self.assertIn(line, text)
        # A crate without text falls back to the canonical one only where it names no holder.
        self.assertNotIn("<copyright holders>", text)
        self.assertNotIn("MISSING LICENSE TEXT", text)

    def test_ffi_keeps_openh264_and_vendored_texts(self):
        text = self.generate("--crate", "moq-ffi", "--features", "openh264", "--target", "aarch64-apple-ios")
        for line in (
            "Copyright (c) Ralf Biedert",
            "Copyright (c) 2013, Cisco Systems",
            "Copyright (c)  2024, ARM Ltd.",
            "Copyright (c) Steven Sheldon",
            "Xiph.Org Foundation",
            "Independent JPEG Group License: jpeg-encoder",
        ):
            self.assertIn(line, text)

    def test_unaccepted_license_fails(self):
        root = self.root(self.about().replace('    "ISC",\n', "", 1))
        result = self.run_notices("generate", "--crate", "moq-relay", "--output", self.dir / "out", root=root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to satisfy license requirements", result.stderr)

    def test_crate_without_text_fails(self):
        root = self.root(self.without_clarification(self.about(), "web-transport-proto"))
        result = self.run_notices("generate", "--crate", "moq-relay", "--output", self.dir / "out", root=root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("MISSING LICENSE TEXT: web-transport-proto", result.stderr)

    def test_stale_clarification_fails(self):
        about = self.about()
        pattern = r'(\[futures-channel\.clarify\].*?checksum = ")[0-9a-f]+'
        stale = re.sub(pattern, r"\g<1>" + "0" * 64, about, count=1, flags=re.DOTALL)
        self.assertNotEqual(about, stale)
        root = self.root(stale)
        result = self.run_notices("generate", "--crate", "moq-relay", "--output", self.dir / "out", root=root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no longer matches", result.stderr)

    def test_unreviewed_authored_version_fails(self):
        script = (ROOT / "sh/notices.sh").read_text(encoding="utf-8")
        root = self.root(self.about(), script.replace("hex-slice@0.1.4", "hex-slice@0.1.3", 1))
        result = self.run_notices("generate", "--crate", "moq-relay", "--output", self.dir / "out", root=root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("hex-slice@0.1.4 has a license text written here", result.stderr)

    def test_collect_unions_staged_sections(self):
        header = "Third-party notices\n"
        shared = "\f\nMIT License: shared 1.0.0\n\nCopyright (c) Shared\n"
        slices = {
            "x86_64-unknown-linux-gnu": header + shared + "\f\nMIT License: linux 1.0.0\n\nCopyright (c) Linux\n",
            "aarch64-apple-darwin": header + "\f\nMIT License: apple 1.0.0\n\nCopyright (c) Apple\n" + shared,
        }
        args = []
        for target, text in slices.items():
            (self.dir / target).mkdir()
            (self.dir / target / "THIRD-PARTY-NOTICES").write_text(text, encoding="utf-8")
            args.append(f"{target}={self.dir / target}")
        result = self.run_notices("collect", "--version", "1.2.3", "--output", self.dir / "out", *args)
        self.assertEqual(result.returncode, 0, result.stderr)
        text = (self.dir / "out").read_text(encoding="utf-8")
        self.assertEqual(text.count("Third-party notices"), 1)
        self.assertEqual(text.count("Copyright (c) Shared"), 1)
        self.assertIn("Copyright (c) Linux", text)
        self.assertIn("Copyright (c) Apple", text)

        # Missing notices fail, even at a version released without them: this tree's own
        # build shares 0.22.0 with that release, but not its dependencies.
        empty = self.dir / "empty"
        empty.mkdir()
        for version in ("0.22.0", "1.2.3"):
            result = self.run_notices("collect", "--version", version, "--output", self.dir / "out", f"x={empty}")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("THIRD-PARTY-NOTICES is missing", result.stderr)
        # Only a release from before they were staged regenerates them from its tag.
        result = self.run_notices(
            "collect", "--version", "1.2.3", "--from-tag", "--output", self.dir / "out", f"x={empty}"
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("is no release staged without notices", result.stderr)
        (empty / "THIRD-PARTY-NOTICES").write_text("")
        result = self.run_notices("collect", "--version", "1.2.3", "--output", self.dir / "out", f"x={empty}")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("is empty", result.stderr)


if __name__ == "__main__":
    unittest.main()
