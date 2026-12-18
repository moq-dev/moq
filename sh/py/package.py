#!/usr/bin/env python3
"""Build the moq-rs wrapper sdist and wheel into py/dist.

usage: package.py [FFI_VERSION]

With FFI_VERSION (the moq-ffi release the wrapper ships against), the built
metadata requires `moq-ffi ~= FFI_VERSION`, so installing or upgrading the
wrapper also upgrades an older moq-ffi patch in the same minor that lacks API
the wrapper imports. The checked-in floor stays at the minor's `.0` so the
workspace keeps resolving moq-ffi locally; it is restored after the build.
"""

import re
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

PY = Path(__file__).resolve().parents[2] / "py"
PYPROJECT = PY / "moq-rs/pyproject.toml"
REQUIREMENT = re.compile(r'"moq-ffi ~= (\d+)\.(\d+)\.(\d+)"')
VERSION = re.compile(r"(\d+)\.(\d+)\.(\d+)")


def raise_floor(text: str, ffi: str) -> str:
    """Return pyproject text requiring `moq-ffi ~= ffi`, refusing a different minor or a lower floor."""
    version = VERSION.fullmatch(ffi)
    if not version:
        raise ValueError(f"moq-ffi version must be MAJOR.MINOR.PATCH: {ffi!r}")
    found = REQUIREMENT.findall(text)
    if len(found) != 1:
        raise ValueError(f'expected one "moq-ffi ~= X.Y.Z" dependency in {PYPROJECT}, found {len(found)}')
    floor = tuple(map(int, found[0]))
    target = tuple(map(int, version.groups()))
    if target[:2] != floor[:2] or target < floor:
        raise ValueError(f"moq-ffi {ffi} is outside the wrapper's requirement ~= {'.'.join(map(str, floor))}")
    return REQUIREMENT.sub(f'"moq-ffi ~= {ffi}"', text)


def requires(wheel: Path) -> list[str]:
    with zipfile.ZipFile(wheel) as archive:
        metadata = next(name for name in archive.namelist() if name.endswith(".dist-info/METADATA"))
        lines = archive.read(metadata).decode().splitlines()
    return [line.removeprefix("Requires-Dist: ") for line in lines if line.startswith("Requires-Dist: ")]


def main(args: list[str]) -> None:
    if len(args) > 1:
        sys.exit(__doc__)
    ffi = args[0] if args else None
    # `uv build` has no --locked, so validate the lock against the checked-in manifest first.
    subprocess.run(["uv", "lock", "--check"], cwd=PY, check=True)
    dist = PY / "dist"
    shutil.rmtree(dist, ignore_errors=True)
    original = PYPROJECT.read_text()
    try:
        if ffi:
            PYPROJECT.write_text(raise_floor(original, ffi))
        subprocess.run(["uv", "build", "--package", "moq-rs", "--out-dir", str(dist)], cwd=PY, check=True)
    finally:
        PYPROJECT.write_text(original)
    if ffi:
        (wheel,) = dist.glob("*.whl")
        ffi_requires = [r for r in requires(wheel) if re.match(r"moq-ffi\b", r)]
        if ffi_requires != [f"moq-ffi~={ffi}"]:
            sys.exit(f"{wheel.name} requires {ffi_requires}, expected ['moq-ffi~={ffi}']")


if __name__ == "__main__":
    main(sys.argv[1:])
