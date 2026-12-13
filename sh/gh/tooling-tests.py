"""Print the repository tooling tests (`just gh test`) a diff can break.

usage: tooling-tests.py CHANGED TEST...

CHANGED lists the changed paths the `tooling` module of sh/dispatch.sh
matched, one per line, or is --all. Prints the TESTs to run, one per line, in
their given order: a changed test, and for a changed script, its sibling tests
(`DIR/NAME.test.*` for `DIR/NAME.*`) and every test naming it by file name
(or, for a Python module, importing it). Any other change, such as a manifest,
lockfile, workflow, config, or a script no test names, runs every test, since
the queue keeps its conservative selection independent of local task inputs. A script that
reaches a test only through another script is left to Nightly's full run.
"""

import re
import sys
from pathlib import Path

SCRIPT = (".py", ".ts", ".mts", ".js", ".mjs", ".cjs", ".sh")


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
