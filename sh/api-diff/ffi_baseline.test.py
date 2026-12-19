#!/usr/bin/env python3
"""Unit tests for sh/api-diff/ffi_baseline.py (used by sh/api-diff/ffi.sh)."""

from __future__ import annotations

import io
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ffi_baseline as fb


def release(tag: str, assets: list[str | dict], *, draft: bool = False, prerelease: bool = False) -> dict:
    return {
        "tag_name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "assets": [{"name": a, "state": "uploaded"} if isinstance(a, str) else a for a in assets],
    }


def fetch_pages(*pages: list[dict]):
    calls: list[int] = []

    def fetch(page: int) -> list[dict]:
        calls.append(page)
        return pages[page - 1] if page <= len(pages) else []

    return fetch, calls


class ResolveTest(unittest.TestCase):
    def test_cut_uses_first_published_patch_per_surface(self):
        fetch, _ = fetch_pages(
            [
                release("libmoq-v0.23.0", []),
                release("libmoq-v0.22.10", []),
                release("moq-ffi-v0.22.0", ["MoqFFI.xcframework.zip"]),
            ]
            + [release("other", [])] * (fb.PER_PAGE - 3),
            [
                release("libmoq-v0.22.2", ["moq.zip"]),
                release("libmoq-v0.22.0", [], draft=True),
                release("libmoq-v0.21.0", []),
            ],
        )
        self.assertEqual(
            fb.resolve(fetch, "0.22"),
            (("libmoq-v0.22.2", "moq.zip"), ("moq-ffi-v0.22.0", "MoqFFI.xcframework.zip")),
        )

    def test_prefers_linux_archives_on_complete_newest_releases(self):
        fetch, calls = fetch_pages(
            [
                release(
                    "moq-ffi-v0.22.3",
                    [
                        "MoqFFI.xcframework.zip",
                        "moq-ffi-0.22.3-x86_64-unknown-linux-gnu-libmoq_ffi.so",
                        "moq-ffi-default-0.22.3-aarch64-apple-darwin.tar.gz",
                        "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz",
                        "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz.sha256",
                    ],
                ),
                release(
                    "libmoq-v0.22.3",
                    [
                        "SHA256SUMS",
                        "moq-0.22.3-x86_64-pc-windows-msvc.zip",
                        "moq-0.22.3-aarch64-apple-darwin.tar.gz",
                        "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz",
                    ],
                ),
            ]
        )
        self.assertEqual(
            fb.resolve(fetch),
            (
                ("libmoq-v0.22.3", "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz"),
                ("moq-ffi-v0.22.3", "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz"),
            ),
        )
        self.assertEqual(calls, [1])

    def test_stays_on_newest_partial_release_via_xcframework_and_windows_zip(self):
        # Mirrors moq-ffi-v0.22.4 where Windows failed and only Apple/Swift assets published:
        # must diff against 0.22.4 via MoqFFI.xcframework.zip rather than falling back to 0.22.3.
        fetch, calls = fetch_pages(
            [
                release(
                    "moq-ffi-v0.22.4",
                    [
                        "moq-ffi-0.22.4-swift-ffi.tar.gz",
                        "MoqFFI.xcframework.zip",
                        "SHA256SUMS",
                    ],
                ),
                release("libmoq-v0.22.4", ["moq-0.22.4-x86_64-pc-windows-msvc.zip", "SHA256SUMS"]),
                release("moq-ffi-v0.22.3", ["moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz"]),
                release("libmoq-v0.22.3", ["moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz"]),
            ]
        )
        self.assertEqual(
            fb.resolve(fetch),
            (
                ("libmoq-v0.22.4", "moq-0.22.4-x86_64-pc-windows-msvc.zip"),
                ("moq-ffi-v0.22.4", "MoqFFI.xcframework.zip"),
            ),
        )
        self.assertEqual(calls, [1])

    def test_uses_bare_shared_lib_before_xcframework_on_partial_ffi_release(self):
        fetch, _ = fetch_pages(
            [
                release(
                    "moq-ffi-v0.22.4",
                    [
                        "MoqFFI.xcframework.zip",
                        "moq-ffi-0.22.4-aarch64-apple-darwin-libmoq_ffi.dylib",
                        "moq-ffi-0.22.4-x86_64-unknown-linux-gnu-libmoq_ffi.so",
                    ],
                ),
                release("libmoq-v0.22.3", ["moq-0.22.3-aarch64-apple-darwin.tar.gz"]),
            ]
        )
        self.assertEqual(
            fb.resolve(fetch),
            (
                ("libmoq-v0.22.3", "moq-0.22.3-aarch64-apple-darwin.tar.gz"),
                ("moq-ffi-v0.22.4", "moq-ffi-0.22.4-x86_64-unknown-linux-gnu-libmoq_ffi.so"),
            ),
        )

    def test_skips_drafts_prereleases_and_non_uploaded_assets(self):
        fetch, _ = fetch_pages(
            [
                release("libmoq-v0.22.5", ["moq-0.22.5-x86_64-unknown-linux-gnu.tar.gz"], draft=True),
                release("libmoq-v0.22.5-rc.1", ["moq-0.22.5-rc.1-x86_64-unknown-linux-gnu.tar.gz"], prerelease=True),
                release("moq-ffi-v0.22.5", ["moq-ffi-default-0.22.5-x86_64-unknown-linux-gnu.tar.gz"], draft=True),
                release(
                    "moq-ffi-v0.22.5-rc.1",
                    ["moq-ffi-default-0.22.5-rc.1-x86_64-unknown-linux-gnu.tar.gz"],
                    prerelease=True,
                ),
                release(
                    "libmoq-v0.22.3",
                    [
                        {"name": "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "starter"},
                        {"name": "moq-0.22.3-aarch64-apple-darwin.tar.gz", "state": "uploaded"},
                    ],
                ),
                release(
                    "moq-ffi-v0.22.3",
                    [
                        {"name": "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "starter"},
                        {"name": "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz.sha256", "state": "uploaded"},
                        {"name": "MoqFFI.xcframework.zip", "state": "uploaded"},
                    ],
                ),
            ]
        )
        self.assertEqual(
            fb.resolve(fetch),
            (
                ("libmoq-v0.22.3", "moq-0.22.3-aarch64-apple-darwin.tar.gz"),
                ("moq-ffi-v0.22.3", "MoqFFI.xcframework.zip"),
            ),
        )

    def test_paginates_until_both_newest_releases_found(self):
        page1 = [release(f"moq-relay-v0.22.{i}", []) for i in range(fb.PER_PAGE)]
        page2 = [
            release("libmoq-v0.22.3", ["moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz"]),
            release("moq-ffi-v0.22.3", ["moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz"]),
        ]
        fetch, calls = fetch_pages(page1, page2)
        self.assertEqual(
            fb.resolve(fetch),
            (
                ("libmoq-v0.22.3", "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz"),
                ("moq-ffi-v0.22.3", "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz"),
            ),
        )
        self.assertEqual(calls, [1, 2])

    def test_fails_closed_when_newest_release_has_no_usable_artifact(self):
        # Even when an older complete release exists, must refuse to fall back to it.
        fetch, _ = fetch_pages(
            [
                release("moq-ffi-v0.22.4", ["SHA256SUMS", "moq-ffi-0.22.4-swift-ffi.tar.gz"]),
                release("moq-ffi-v0.22.3", ["moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz"]),
                release("libmoq-v0.22.3", ["moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz"]),
            ]
        )
        with self.assertRaisesRegex(RuntimeError, r"moq-ffi-v0\.22\.4.*no usable artifact"):
            fb.resolve(fetch)

    def test_fails_loud_when_no_published_release_exists(self):
        fetch, _ = fetch_pages([release("moq-ffi-v0.22.3", ["moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz"])])
        with self.assertRaisesRegex(RuntimeError, r"no published libmoq-v\* release found"):
            fb.resolve(fetch)


class ExtractTest(unittest.TestCase):
    def test_extract_c_header_from_tar_and_zip(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            tar_path = tmp / "moq-0.22.3-linux.tar.gz"
            with tarfile.open(tar_path, "w:gz") as tf:
                data = b"int moq_tar(void);\n"
                info = tarfile.TarInfo("moq-0.22.3/include/moq.h")
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
            out_tar = fb.extract_c_header(tar_path, tmp / "tar.h")
            self.assertEqual(out_tar.read_bytes(), b"int moq_tar(void);\n")

            zip_path = tmp / "moq-0.22.3-win.zip"
            with zipfile.ZipFile(zip_path, "w") as zf:
                zf.writestr("moq-0.22.3-x86_64-pc-windows-msvc/include/moq.h", b"int moq_zip(void);\n")
            out_zip = fb.extract_c_header(zip_path, tmp / "zip.h")
            self.assertEqual(out_zip.read_bytes(), b"int moq_zip(void);\n")

    def test_extract_ffi_lib_from_tar_zip_and_bare(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)

            # macOS C++ tarball contains both .dylib and .a; prefers .dylib.
            tar_path = tmp / "moq-ffi-default-0.22.3-darwin.tar.gz"
            with tarfile.open(tar_path, "w:gz") as tf:
                for name, body in [("lib/libmoq_ffi.a", b"static"), ("lib/libmoq_ffi.dylib", b"shared")]:
                    info = tarfile.TarInfo(name)
                    info.size = len(body)
                    tf.addfile(info, io.BytesIO(body))
            extracted_tar = fb.extract_ffi_lib(tar_path, tmp / "out-tar")
            self.assertEqual(extracted_tar.name, "libmoq_ffi.dylib")
            self.assertEqual(extracted_tar.read_bytes(), b"shared")

            # Swift XCFramework zip extracts macos-arm64/libmoq_ffi.a.
            zip_path = tmp / "MoqFFI.xcframework.zip"
            with zipfile.ZipFile(zip_path, "w") as zf:
                zf.writestr("MoqFFI.xcframework/ios-arm64/libmoq_ffi.a", b"ios")
                zf.writestr("MoqFFI.xcframework/macos-arm64/libmoq_ffi.a", b"macos")
            extracted_zip = fb.extract_ffi_lib(zip_path, tmp / "out-zip")
            self.assertEqual(extracted_zip.name, "libmoq_ffi.a")
            self.assertEqual(extracted_zip.read_bytes(), b"macos")

            # Bare shared library copies cleanly.
            bare_path = tmp / "moq-ffi-0.22.4-x86_64-unknown-linux-gnu-libmoq_ffi.so"
            bare_path.write_bytes(b"elf")
            extracted_bare = fb.extract_ffi_lib(bare_path, tmp / "out-bare")
            self.assertEqual(extracted_bare.name, bare_path.name)
            self.assertEqual(extracted_bare.read_bytes(), b"elf")


if __name__ == "__main__":
    unittest.main()
