"""Compare each published package's minimum runtime or toolchain against a baseline commit.

Usage: python3 sh/api-diff/floors.py BASE

Raising `requires-python`, `rust-version`, or an `engines` entry strands consumers on the
older runtime just as an API break does. Prints a tab-separated `surface, baseline, result`
line per moved floor, for `sh/api-diff/run.sh`: `break` when it rose or was first declared,
`lowered` when it fell or was dropped. A package or name new since BASE has no floor to raise.

Only the minimum counts: an upper bound or `!=` is ignored, and of `||` alternatives the
lowest decides. A range this can't read is an error, never a pass.
"""

import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

PYTHON = ("pyproject.toml", "py/moq-rs/pyproject.toml")
# Every file a floor is declared in; scope.py runs this check when one changes.
MANIFEST = re.compile(r"^(Cargo\.toml|rs/(.+/)?Cargo\.toml|js/[^/]+/package\.json|(py/moq-rs/)?pyproject\.toml)$")

COMPARATOR = re.compile(r"(>=|<=|~=|==|!=|\^|~|=|<|)v?((?:\d+\.){0,2}(?:\d+|[*xX])|(?:\d+\.){3}[*xX])")


def minimum(spec):
    """The lowest version a PEP 440, npm, or Cargo `rust-version` range admits, as a triple."""

    def lowest(alternative):
        bounds = [(0, 0, 0)]
        for clause in re.sub(r"([<>=~^!])\s+", r"\1", alternative).replace(",", " ").split():
            # Refuses `>`, a prerelease, and a hyphen range, whose minimum isn't simply the version named.
            match = COMPARATOR.fullmatch(clause)
            if match is None:
                raise ValueError(f"unsupported version range: {spec!r}")
            if match[1] not in ("<", "<=", "!="):
                parts = [int(part) for part in match[2].split(".") if part.isdigit()]
                bounds.append((*parts, 0, 0, 0)[:3])
        return max(bounds)

    return min(lowest(alternative) for alternative in spec.split("||"))


def floors(paths, read):
    """`{(package, floor): range}` over the published packages among `paths`; `read(path)` is a file's text."""
    found = {}
    for path in PYTHON:
        if path in paths:
            project = tomllib.loads(read(path))["project"]
            found[project["name"], "requires-python"] = project.get("requires-python")

    workspace = tomllib.loads(read("Cargo.toml"))["workspace"].get("package", {})
    for path in paths:
        if path.startswith("js/") and MANIFEST.match(path):
            manifest = json.loads(read(path))
            if manifest.get("scripts", {}).get("release") and not manifest.get("private"):
                # The bare name, so an engine first declared later still finds its package.
                found[manifest["name"], "engines"] = None
                for engine, spec in manifest.get("engines", {}).items():
                    found[manifest["name"], f"engines.{engine}"] = spec
        elif path.startswith("rs/") and MANIFEST.match(path):
            package = tomllib.loads(read(path)).get("package")
            if package is None:
                continue

            def field(key, package=package):
                value = package.get(key)
                return workspace.get(key) if isinstance(value, dict) else value

            if field("publish") not in (False, []):
                found[package["name"], "rust-version"] = field("rust-version")
    return found


def compare(old, new):
    """The moved floors between two `floors()` results, as `(surface, baseline, result)` rows."""
    packages = {name for name, _ in old} & {name for name, _ in new}
    for name, floor in sorted(old.keys() | new.keys()):
        if name not in packages:
            continue
        before, after = old.get((name, floor)), new.get((name, floor))
        low, high = minimum(before or "*"), minimum(after or "*")
        if low != high:
            result = "break" if high > low else "lowered"
            yield f"{name} {floor} {after or 'none'}", before or "none", result


def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    base = git("rev-parse", "--verify", f"{sys.argv[1]}^{{commit}}").strip()
    tracked = git("ls-files", "--cached", "--others", "--exclude-standard").splitlines()
    new = floors([path for path in tracked if (ROOT / path).is_file()], lambda path: (ROOT / path).read_text())
    old = floors(git("ls-tree", "-r", "--name-only", base).splitlines(), lambda path: git("show", f"{base}:{path}"))
    for surface, baseline, result in compare(old, new):
        # `||` would split the report's Markdown table cell.
        print(surface.replace("|", "\\|"), baseline.replace("|", "\\|"), result, sep="\t")


if __name__ == "__main__":
    main()
