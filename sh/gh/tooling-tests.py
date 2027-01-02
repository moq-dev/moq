"""Print the repository tooling tests (`just gh test`) a diff can break.

usage: tooling-tests.py CHANGED TEST... | --list [GROUP]

--list finds the tests under the directories below and prints the command that
runs each, one per line, so adding one there registers it. GROUP prints only
those of one `tooling` task in quest.toml, which caches them together.

CHANGED lists the changed paths the `tooling` module of sh/dispatch.sh
matched, one per line, or is --all. Prints the TESTs to run, one per line, in
their given order: a changed test, and for a changed script, its sibling tests
(`DIR/NAME.test.*` for `DIR/NAME.*`) and every test naming it by file name
(or, for a Python module, importing it). Any other change, such as a manifest,
lockfile, workflow, config, or a script no test names, runs every test, since
the queue doesn't consult quest.toml's per-test paths. A script that reaches
a test only through another script is left to Nightly's full run.
"""

import re
import subprocess
import sys
from pathlib import Path

SCRIPT = (".py", ".ts", ".mts", ".js", ".mjs", ".cjs", ".sh")

# Directories searched for tests, with their subdirectories, except a package's,
# whose own `bun test` runs its tests.
TREES = ("sh", "infra/maven")
# Directories searched without their subdirectories, which are packages.
FLAT = ("bench", "infra/go")
# Tests of the scripts beside a suite that `just test` runs.
SINGLE = ("test/smoke/runner.test.py", "test/interop/staging.test.py", "test/interop/scope.test.py")
# The quest.toml task of a test, by path prefix; any other test's is `tooling`.
GROUPS = {
    # These read sources and manifests across the tree, so any file is an input.
    "sh/rs/": "tooling-tree",
    "sh/js/": "tooling-tree",
    "sh/dispatch-query.test.py": "tooling-tree",
    "sh/quest-tasks.test.py": "tooling-tree",
    # Half a minute, which other script edits need not repeat.
    "sh/api-diff/": "tooling-api-diff",
}


def discover() -> list[str]:
    """Every tooling test, largest first, so the slow ones start first."""
    tracked = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *TREES, *FLAT, *SINGLE],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    ).stdout.split("\0")
    # `just gh check` runs these whole on every diff that can break them.
    checked = {line.split()[-1].removeprefix("./") for line in Path("sh/gh/check.txt").read_text().splitlines()}

    def owned(path: Path) -> bool:
        if str(path) in SINGLE:
            return True
        root = next(root for root in map(Path, (*TREES, *FLAT)) if path.is_relative_to(root))
        if str(root) in FLAT:
            return path.parent == root
        parents = [parent for parent in path.parents if parent != root and parent.is_relative_to(root)]
        return not any((parent / "package.json").is_file() for parent in parents)

    tests = {
        path
        for path in map(Path, filter(re.compile(r"\.test\.(py|ts|sh)$").search, tracked))
        if path.is_file() and str(path) not in checked and owned(path)
    }
    return [str(path) for path in sorted(tests, key=lambda path: (-path.stat().st_size, path))]


def group(test: str) -> str:
    return next((name for prefix, name in GROUPS.items() if test.startswith(prefix)), "tooling")


def command(test: str) -> str:
    """The command that runs a test; `bun test` takes a bare path as a substring filter."""
    return {".py": f"python3 {test}", ".ts": f"bun test ./{test}", ".sh": test}[Path(test).suffix]


def script(path: str) -> bool:
    if path.endswith(SCRIPT):
        return True
    file = Path(path)
    if file.suffix or not file.is_file():
        return False
    with file.open("rb") as f:
        return f.read(2) == b"#!"


def mentions(text: str, path: str) -> bool:
    """Whether text names the script at path, or imports it as a module."""
    if re.search(rf"(?<![\w.-]){re.escape(Path(path).name)}(?![\w-])", text):
        return True
    stem = re.escape(Path(path).stem)
    if path.endswith(".py"):
        return bool(re.search(rf"\b(import|from)\s+{stem}\b", text))
    return bool(re.search(rf"""[/"']{stem}(\.[mc]?[jt]s)?["']""", text))


def select(changed: list[str], tests: list[str]) -> list[str]:
    texts = {test: Path(test).read_text(errors="replace") for test in tests if Path(test).is_file()}
    reached = set()
    for path in changed:
        if path in tests:
            reached.add(path)
            continue
        if not script(path):
            return tests
        stem = Path(path).name.split(".")[0]
        hits = {
            test
            for test in tests
            if (Path(test).parent == Path(path).parent and Path(test).name.split(".")[0] == stem)
            or mentions(texts.get(test, ""), path)
        }
        if not hits:
            return tests
        reached |= hits
    return [test for test in tests if test in reached]


def main() -> None:
    if sys.argv[1:2] == ["--list"] and len(sys.argv) <= 3:
        tests = [test for test in discover() if sys.argv[2:] in ([], [group(test)])]
        if not tests:
            sys.exit(f"tooling-tests.py: no tests in {' '.join(sys.argv[2:]) or 'the tree'}")
        print("\n".join(map(command, tests)))
        return
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    tests = sys.argv[2:]
    if sys.argv[1] == "--all":
        picked = tests
    else:
        changed = [line for line in Path(sys.argv[1]).read_text().splitlines() if line]
        picked = select(changed, tests)
    print("\n".join(picked))


if __name__ == "__main__":
    main()
