"""Verify sh/notices.py finds license files, fails on missing text, and keeps notices that matter."""

import importlib.util
import io
import json
import shutil
import tarfile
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

    def crate(self, name, version="1.0.0", license="MIT", files=None, local=False):
        for path, text in (files or {}).items():
            self.write(f"{name}/{path}", text)
        (self.dir / name).mkdir(exist_ok=True)
        return notices.Crate(name, version, license, self.dir / name, local)

    def relative(self, paths):
        return sorted(str(p.relative_to(self.dir)) for p in paths)

    def test_license_files_split_primary_from_supplemental(self):
        primary = ["COPYING", "LICENSE-MIT", "LICENSE.libva", "license.txt"]
        supplemental = ["NOTICE", "src/gcc/PATENTS", "vendor/zlib/LICENSE"]
        skipped = ["src/copying.rs", "src/licensee.rs", "tests/LICENSE", "README.md"]
        skipped += ["nested/Cargo.toml", "nested/LICENSE"]
        for path in primary + supplemental + skipped:
            self.write(path)
        found = notices.license_files(self.dir)
        self.assertEqual(self.relative(found[0]), primary)
        self.assertEqual(self.relative(found[1]), sorted(supplemental))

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
        with self.assertRaisesRegex(notices.MissingText, "bare 1.0.0 \\(MIT\\)"):
            notices.texts([self.crate("bare")])

    def test_supplemental_text_is_not_primary(self):
        # A NOTICE alone does not license the crate.
        with self.assertRaises(notices.MissingText):
            notices.texts([self.crate("noticed", files={"NOTICE": "Portions by Someone\n"})])

    def test_holder_free_license_stands_in(self):
        found = notices.texts([self.crate("bare", license="MIT OR Apache-2.0")])
        (text,) = found
        self.assertIn("Apache License", text)
        self.assertEqual(found[text], {"bare"})

    def test_vendored_text_is_bound_to_its_versions(self):
        found = notices.texts([self.crate("hex-slice", version="0.1.4")])
        self.assertTrue(any("Ceri Storey" in text for text in found))
        with self.assertRaisesRegex(notices.MissingText, "hex-slice 9.9.9"):
            notices.texts([self.crate("hex-slice", version="9.9.9")])

    def test_supplements_add_source_headers(self):
        name, (_, versions) = next(iter(notices.SUPPLEMENTS.items()))
        found = notices.texts([self.crate(name, version=min(versions), files={"LICENSE-MIT": MIT})])
        self.assertGreater(len(found), 1)
        self.assertIn(MIT, found)
        with self.assertRaises(notices.MissingText):
            notices.texts([self.crate(name, version="0.0.0", files={"LICENSE-MIT": MIT})])

    def test_workspace_crate_keeps_only_a_distinct_license(self):
        ours = (ROOT / "LICENSE-MIT").read_text()
        apache = (ROOT / "LICENSE-APACHE").read_text()
        found = notices.texts(
            [
                self.crate("fork", files={"LICENSE-MIT": MIT, "LICENSE-APACHE": apache}, local=True),
                self.crate("plain", files={"LICENSE-MIT": ours}, local=True),
            ]
        )
        self.assertEqual(found, {MIT: {"fork"}})

    def test_render_parses_back(self):
        found = {MIT: {"a", "b"}, "Other text\n\nwith a blank line\n": {"c"}}
        rendered = notices.render("moq-relay", found)
        self.assertIn("moq-relay, the relay server", rendered)
        self.assertEqual(notices.parse(rendered), found)

    def test_dirs_reads_tarballs_and_git_checkouts(self):
        # A crates.io tarball holds one directory; a git checkout holds the package anywhere.
        archive = self.dir / "tarred-1.0.0.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            for path, text in {"Cargo.toml": '[package]\nname = "tarred"\nlicense = "MIT"\n', "LICENSE": MIT}.items():
                data = text.encode()
                info = tarfile.TarInfo(f"tarred-1.0.0/{path}")
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        self.write("git/LICENSE", "The repository's own\n")
        self.write("git/crates/other/Cargo.toml", '[package]\nname = "other"\n')
        self.write("git/crates/gitted/Cargo.toml", '[package]\nname = "gitted"\nlicense = "MIT OR Apache-2.0"\n')
        manifest = self.write(
            "manifest.json",
            json.dumps(
                [
                    {"name": "tarred", "version": "1.0.0", "src": str(archive), "local": False},
                    {"name": "gitted", "version": "0.1.0", "src": str(self.dir / "git"), "local": False},
                ]
            ),
        )
        scratch = self.dir / "scratch"
        scratch.mkdir()
        found = notices.texts(notices.dir_crates(manifest, scratch))
        self.assertEqual(found[MIT], {"tarred"})
        self.assertEqual({n for names in found.values() for n in names}, {"tarred", "gitted"})
        self.assertFalse(any("repository's own" in text for text in found))

    def run_main(self, *argv):
        saved, notices.sys.argv = notices.sys.argv, ["notices.py", *argv]
        self.addCleanup(setattr, notices.sys, "argv", saved)
        return notices.main()

    def test_collect_regenerates_only_unstaged_libraries_as_released(self):
        staged = self.dir / "staged"
        staged.mkdir()
        (staged / "THIRD-PARTY-NOTICES").write_text(notices.render("moq-ffi", {MIT: {"a"}}))
        calls = []

        def cargo_crates(root, crate, targets, features):
            calls.append((root, crate, targets, features))
            return [self.crate("b", files={"LICENSE": "Copyright B\n"})]

        for name, fake in (("checkout", lambda ref, into: f"tree of {ref}"), ("cargo_crates", cargo_crates)):
            saved = getattr(notices, name)
            setattr(notices, name, fake)
            self.addCleanup(setattr, notices, name, saved)
        output = self.dir / "out"
        args = ["collect", "--ref=moq-ffi-v0.22.3", f"--output={output}"]
        self.assertEqual(self.run_main(*args, f"x86_64-unknown-linux-gnu={staged}"), 0)
        self.assertEqual(calls, [])
        self.assertEqual(notices.parse(output.read_text()), {MIT: {"a"}})
        # A released library was built by `cargo build-ffi`, with openh264.
        self.assertEqual(self.run_main(*args, f"x86_64-unknown-linux-gnu={staged}", f"aarch64-apple-ios={self.dir}"), 0)
        released = ("tree of moq-ffi-v0.22.3", "moq-ffi", ["aarch64-apple-ios"], ["--features=openh264"])
        self.assertEqual(calls, [released])
        self.assertEqual(notices.parse(output.read_text()), {MIT: {"a"}, "Copyright B\n": {"b"}})
        # Only a release from before libraries staged notices may lack them, and a staged
        # file must hold some.
        for ref in ([], ["--ref=moq-ffi-v0.23.0"]):
            self.assertEqual(self.run_main("collect", *ref, f"--output={output}", f"aarch64-apple-ios={self.dir}"), 1)
        (staged / "THIRD-PARTY-NOTICES").write_text("")
        self.assertEqual(self.run_main(*args, f"x86_64-unknown-linux-gnu={staged}"), 1)

    @unittest.skipUnless(shutil.which("cargo"), "cargo resolves the linked crates")
    def test_relay_carries_required_texts(self):
        output = self.dir / "notices"
        args = ["generate", "--crate=moq-relay", "--target=x86_64-unknown-linux-gnu", "--features=jemalloc"]
        self.assertEqual(self.run_main(*args, f"--output={output}"), 0)
        text = output.read_text(encoding="utf-8")
        # futures-channel's and rustls-webpki's source headers, usage's vendored MIT
        # text, our quinn fork's own, and sonora's WebRTC BSD.
        for needle in ("Dmitry Vyukov", "Daniel McCarney", "Jeff Dickey", "The quinn Developers", "WebRTC project"):
            with self.subTest(needle=needle):
                self.assertIn(needle, text)

    @unittest.skipUnless(shutil.which("cargo"), "cargo resolves the linked crates")
    def test_openh264_carries_all_three_attributions(self):
        output = self.dir / "notices"
        args = ["generate", "--crate=moq-ffi", "--target=aarch64-unknown-linux-gnu", "--features=openh264"]
        self.assertEqual(self.run_main(*args, f"--output={output}"), 0)
        text = output.read_text(encoding="utf-8")
        # The Rust wrapper's, the C library's, and the AArch64 assembly's header.
        for needle in ("Ralf Biedert", "Cisco Systems", "ARM Ltd."):
            with self.subTest(needle=needle):
                self.assertIn(needle, text)


if __name__ == "__main__":
    unittest.main()
