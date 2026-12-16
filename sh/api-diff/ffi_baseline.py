"""Select and extract baseline FFI release artifacts for `sh/api-diff/ffi.sh`.

By default, pins each surface (`libmoq-v*` and `moq-ffi-v*`) to its newest published
(non-draft, non-prerelease) GitHub release so an API break in a newly shipped
binding can never be masked by falling back to an older release. When the
preferred Linux archive is missing on that newest release (for example because
one platform job failed), picks another uploaded artifact from the same release
that carries the identical C header or UniFFI metadata, and fails closed if the
selected release has no usable artifact. For a minor cut, select the earliest
published patch per surface instead.
"""

from __future__ import annotations

import fnmatch
import json
import shutil
import subprocess
import sys
import tarfile
import time
import zipfile
from pathlib import Path, PurePosixPath

REPO = "moq-dev/moq"
PER_PAGE = 100

# Ordered by preference within the newest published release.
C_ASSET_PATTERNS = (
    "*-x86_64-unknown-linux-gnu.tar.gz",
    "*.tar.gz",
    "*.zip",
)
FFI_ASSET_PATTERNS = (
    "moq-ffi-default-*-x86_64-unknown-linux-gnu.tar.gz",
    "moq-ffi-default-*.tar.gz",
    "moq-ffi-*-x86_64-unknown-linux-gnu-libmoq_ffi.so",
    "moq-ffi-*-libmoq_ffi.so",
    "moq-ffi-*-libmoq_ffi.dylib",
    "moq-ffi-*-moq_ffi.dll",
    "MoqFFI.xcframework.zip",
)
BARE_FFI_SUFFIXES = (".so", ".dylib", ".dll")
TAR_FFI_MEMBERS = ("lib/libmoq_ffi.so", "lib/libmoq_ffi.dylib", "lib/moq_ffi.dll", "lib/libmoq_ffi.a")


def pick_asset(release: dict, patterns: tuple[str, ...], surface: str) -> str:
    """Return the highest-priority uploaded asset name on `release`, or fail loud."""
    tag = release["tag_name"]
    uploaded = sorted(
        asset["name"]
        for asset in (release.get("assets") or [])
        if asset.get("name") and (asset.get("state") or "uploaded") == "uploaded"
    )
    for pattern in patterns:
        for name in uploaded:
            if fnmatch.fnmatchcase(name, pattern):
                return name
    found = ", ".join(uploaded) if uploaded else "none"
    raise RuntimeError(f"api-diff: selected {surface} release {tag} has no usable artifact (uploaded assets: {found})")


def resolve(fetch_page, minor: str | None = None) -> tuple[tuple[str, str], tuple[str, str]]:
    """Resolve `((c_tag, c_asset), (ffi_tag, ffi_asset))` from paginated releases."""
    surfaces = ("libmoq", "moq-ffi")
    selected: dict[str, dict] = {}
    patches: dict[str, int] = {}
    page = 1
    while True:
        releases = fetch_page(page)
        if not isinstance(releases, list):
            raise RuntimeError(f"api-diff: expected a JSON array of releases on page {page}")
        for release in releases:
            if release.get("draft") or release.get("prerelease"):
                continue
            surface, sep, version = (release.get("tag_name") or "").partition("-v")
            if not sep or surface not in surfaces:
                continue
            if minor is None:
                selected.setdefault(surface, release)
                continue
            series, _, patch = version.rpartition(".")
            if series == minor and patch.isdecimal():
                if surface not in patches or int(patch) < patches[surface]:
                    patches[surface] = int(patch)
                    selected[surface] = release
        if len(releases) < PER_PAGE:
            break
        if minor is None and len(selected) == len(surfaces):
            break
        if all(patches.get(surface) == 0 for surface in surfaces):
            break
        page += 1

    for surface in surfaces:
        if surface not in selected:
            prefix = f"{minor}." if minor else ""
            raise RuntimeError(f"api-diff: no published {surface}-v{prefix}* release found")
    c_release, ffi_release = (selected[surface] for surface in surfaces)
    c_asset = pick_asset(c_release, C_ASSET_PATTERNS, "libmoq")
    ffi_asset = pick_asset(ffi_release, FFI_ASSET_PATTERNS, "moq-ffi")
    return (c_release["tag_name"], c_asset), (ffi_release["tag_name"], ffi_asset)


def fetch_github_page(page: int) -> list[dict]:
    """Fetch one page of GitHub releases via `gh api`, retrying transient failures."""
    cmd = ["gh", "api", f"repos/{REPO}/releases?per_page={PER_PAGE}&page={page}"]
    for attempt in (1, 2, 3):
        result = subprocess.run(cmd, capture_output=True, text=True)
        if result.returncode == 0:
            return json.loads(result.stdout)
        if attempt == 3:
            if result.stderr:
                sys.stderr.write(result.stderr)
            raise RuntimeError(f"api-diff: gh api failed on releases page {page} (exit {result.returncode})")
        print(f"api-diff: retrying after a failed request ({attempt})", file=sys.stderr)
        time.sleep(attempt * 5)
    raise AssertionError("unreachable")


def extract_c_header(archive: Path, dest: Path) -> Path:
    """Extract the single `*/include/moq.h` from a `.tar.gz` or `.zip` archive to `dest`."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    if archive.name.endswith(".tar.gz"):
        with tarfile.open(archive, "r:gz") as tf:
            matches = [
                m for m in tf.getmembers() if m.isfile() and PurePosixPath(m.name).parts[-2:] == ("include", "moq.h")
            ]
            if len(matches) != 1:
                raise RuntimeError(f"api-diff: expected 1 include/moq.h in {archive.name}, found {len(matches)}")
            extracted = tf.extractfile(matches[0])
            assert extracted is not None
            dest.write_bytes(extracted.read())
        return dest
    if archive.name.endswith(".zip"):
        with zipfile.ZipFile(archive) as zf:
            matches = [
                info
                for info in zf.infolist()
                if not info.is_dir() and PurePosixPath(info.filename).parts[-2:] == ("include", "moq.h")
            ]
            if len(matches) != 1:
                raise RuntimeError(f"api-diff: expected 1 include/moq.h in {archive.name}, found {len(matches)}")
            dest.write_bytes(zf.read(matches[0]))
        return dest
    raise RuntimeError(f"api-diff: unsupported libmoq archive format: {archive.name}")


def extract_ffi_lib(artifact: Path, dest_dir: Path) -> Path:
    """Extract a UniFFI-readable library binary from `artifact` into `dest_dir`."""
    dest_dir.mkdir(parents=True, exist_ok=True)
    if artifact.name.endswith(BARE_FFI_SUFFIXES):
        dest = dest_dir / artifact.name
        if artifact.resolve() != dest.resolve():
            shutil.copyfile(artifact, dest)
        return dest
    if artifact.name.endswith(".tar.gz"):
        with tarfile.open(artifact, "r:gz") as tf:
            by_name = {PurePosixPath(m.name).as_posix().lstrip("./"): m for m in tf.getmembers() if m.isfile()}
            for wanted in TAR_FFI_MEMBERS:
                member = by_name.get(wanted)
                if member is not None:
                    dest = dest_dir / PurePosixPath(wanted).name
                    extracted = tf.extractfile(member)
                    assert extracted is not None
                    dest.write_bytes(extracted.read())
                    return dest
        raise RuntimeError(f"api-diff: no moq-ffi library found in {artifact.name}")
    if artifact.name.endswith(".zip"):
        with zipfile.ZipFile(artifact) as zf:
            candidates = sorted(
                (
                    info
                    for info in zf.infolist()
                    if not info.is_dir() and PurePosixPath(info.filename).name == "libmoq_ffi.a"
                ),
                key=lambda info: (0 if "macos-arm64/" in info.filename else 1, info.filename),
            )
            if not candidates:
                raise RuntimeError(f"api-diff: no libmoq_ffi.a found in {artifact.name}")
            dest = dest_dir / "libmoq_ffi.a"
            dest.write_bytes(zf.read(candidates[0]))
            return dest
    raise RuntimeError(f"api-diff: unsupported moq-ffi artifact format: {artifact.name}")


def main(argv: list[str]) -> int:
    if len(argv) in (1, 2) and argv[0] == "select":
        (c_tag, c_asset), (ffi_tag, ffi_asset) = resolve(fetch_github_page, *argv[1:])
        print(f"{c_tag}\t{c_asset}\t{ffi_tag}\t{ffi_asset}")
        return 0
    if len(argv) == 3 and argv[0] == "extract-c-header":
        print(extract_c_header(Path(argv[1]), Path(argv[2])))
        return 0
    if len(argv) == 3 and argv[0] == "extract-ffi-lib":
        print(extract_ffi_lib(Path(argv[1]), Path(argv[2])))
        return 0
    print(
        "usage: ffi_baseline.py select [MINOR] | extract-c-header <archive> <dest> "
        "| extract-ffi-lib <artifact> <dest-dir>",
        file=sys.stderr,
    )
    return 2


if __name__ == "__main__":
    try:
        raise SystemExit(main(sys.argv[1:]))
    except RuntimeError as err:
        print(err, file=sys.stderr)
        raise SystemExit(1) from None
