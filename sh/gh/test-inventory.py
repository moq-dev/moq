"""Fail when an opt-in test or benchmark breaks the convention that names its CI caller.

nextest, `bun test`, and pytest discover ordinary tests themselves; these run
only when something names them:

- an `#[ignore]` Rust test names the `just` recipe that runs it in its reason,
  as in `#[ignore = "needs Bun; run by just test interop"]`, and CI calls that
  recipe; a test named `benchmark_*` may instead be named in a Nightly group
  (sh/gh/nightly.sh);
- a Cargo bench target is named in a Nightly group, by name or by
  `--bench '*'` beside its `-p PACKAGE`;
- a JS bench script (`js/*/bench/*.ts`) is named by its full path, by the
  bench that loads it, by a Nightly group, or by a recipe CI calls;
- a cargo-fuzz target is named in a workflow's fuzz matrix;
- a standalone test script (`*.test.py`, `*.test.sh`, `*.browser.ts`) is named
  by some justfile, workflow, or script.

CI calls a recipe that a workflow step, a workflow matrix's `recipe:`, or a
Nightly group names as `just MODULE RECIPE`, and every recipe such a recipe
names the same way. A local-only target needs an entry in test-inventory.allow
naming the quest that owns it.

Scripted Bun test files need `./` or `/`: a bare path is a substring filter
that also runs same-named tests in generated trees.

`--root DIR` checks another tree, for the tests.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

import tomllib

NIGHTLY = "sh/gh/nightly.sh"
IGNORE = re.compile(r'^[ \t]*#\[ignore(?:\s*=\s*"((?:[^"\\]|\\.)*)")?\]', re.M)
# The test an attribute marks; a macro's `fn $name` goes by its enclosing module.
FUNCTION = re.compile(r"\bfn\s+(\$?\w+)")
MODULE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*\{", re.M)
CALL = re.compile(r"\bjust\s+([\w-]+)(?:\s+([\w-]+))?")
MATRIX = re.compile(r"^\s*-?\s*recipe:\s*(.*)$", re.M)
BUN_TEST = re.compile(r"\bbun test\b([^;&|\n]*)")
BUN_FILE = re.compile(r"\.(?:test|spec|browser)\.[cm]?[jt]sx?$")


def tracked(root: Path, *patterns: str) -> dict[str, str]:
    """Each tracked or new file matching the patterns, by relative path, with its text."""
    output = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *patterns],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return {name: (root / name).read_text(errors="replace") for name in output.split("\0") if (root / name).is_file()}


def recipes(root: Path) -> dict[str, str]:
    """Every recipe's body and dependencies by `module::name`, from just's own parse."""
    dump = json.loads(
        subprocess.run(
            ["just", "--dump", "--dump-format", "json"], cwd=root, check=True, capture_output=True, text=True
        ).stdout
    )
    found = {}

    def walk(module: dict, path: list[str]):
        for name, recipe in module["recipes"].items():
            lines = ["".join(part for part in line if isinstance(part, str)) for line in recipe["body"]]
            lines += [f"just {' '.join([*path, dependency['recipe']])}" for dependency in recipe["dependencies"]]
            found["::".join([*path, name])] = "\n".join(lines)
        for name, child in module["modules"].items():
            walk(child, [*path, name])

    walk(dump, [])
    return found


def resolve(first: str, second: str, bodies: dict[str, str]) -> str:
    return f"{first}::{second}" if second and f"{first}::{second}" in bodies else first


def called(texts: list[str], bodies: dict[str, str]) -> set[str]:
    """The recipes the texts name, and every recipe those name in turn."""
    pending, seen = list(texts), set()
    while pending:
        text = pending.pop()
        calls = CALL.findall(text)
        for line in MATRIX.findall(text):
            for entry in line.strip("[] ").split(","):
                entry = entry.strip(" \"'")
                if match := CALL.match(f"just {entry}"):
                    calls.append(match.groups(""))
        for first, second in calls:
            name = resolve(first, second, bodies)
            if name in bodies and name not in seen:
                seen.add(name)
                pending.append(bodies[name])
    return seen


def bench_targets(root: Path, manifests: dict[str, str]) -> list[tuple[str, str, str]]:
    """Each Cargo bench target as (package, target, manifest), as Cargo discovers them."""
    found = []
    for name, text in manifests.items():
        manifest = tomllib.loads(text)
        package = manifest.get("package")
        if not package:
            continue
        directory = (root / name).parent
        targets = {entry["name"] for entry in manifest.get("bench", [])}
        if package.get("autobenches", True):
            targets |= {path.stem for path in directory.glob("benches/*.rs")}
            targets |= {path.parent.name for path in directory.glob("benches/*/main.rs")}
        found += [(package["name"], target, name) for target in sorted(targets)]
    return found


def inventory(root: Path) -> tuple[dict[str, str], list[str]]:
    """Every target that breaks the convention as {key: where}, and errors in the inputs."""
    bodies = recipes(root)
    workflows = tracked(root, ".github/workflows/*.yml", ".github/actions/*/action.yml")
    nightly = (root / NIGHTLY).read_text() if (root / NIGHTLY).is_file() else ""
    ci = called([*workflows.values(), nightly], bodies)
    # nextest's `test(NAME)` matches every test whose path contains NAME.
    filters = re.findall(r"test\(=?(?:\w+::)*(\w+)\)", nightly)
    orphans: dict[str, str] = {}

    for name, text in tracked(root, "*.rs").items():
        for match in IGNORE.finditer(text):
            function = FUNCTION.search(text, match.end())
            if not function:
                continue
            test = function.group(1)
            if test.startswith("$"):
                test = ([module.group(1) for module in MODULE.finditer(text, 0, match.start())] or [test])[-1]
            reason = match.group(1) or ""
            benched = test.startswith("benchmark_") and any(name in test for name in filters)
            if not benched and not any(resolve(*call, bodies) in ci for call in CALL.findall(reason)):
                orphans[f"ignore {name}::{test}"] = f"{name}:{text.count(chr(10), 0, match.start()) + 1}"

    commands = re.sub(r"\\\n\s*", " ", nightly).splitlines()
    for package, target, manifest in bench_targets(root, tracked(root, "Cargo.toml", "*/Cargo.toml")):
        named = re.search(rf"\b{target}\b", nightly) or any(
            "--bench '*'" in line and re.search(rf"-p {re.escape(package)}(\s|$)", line) for line in commands
        )
        if not named:
            orphans[f"bench {package}::{target}"] = manifest

    fuzzing = "\n".join(text for text in workflows.values() if " fuzz " in text)
    for name in tracked(root, "rs/*/fuzz/fuzz_targets/*.rs"):
        stem = Path(name).stem
        if not re.search(rf"\b{stem}\b", fuzzing):
            orphans[f"fuzz {stem}"] = name

    sources = tracked(root, "*justfile", "*.sh", "*.py", "*.ts", "*.mts", "*.js", "*.yml", "*package.json")
    reached = "\n".join(bodies[name] for name in ci)
    for name in tracked(root, "js/*/bench/*.ts", "js/*/bench/**/*.ts"):
        if name.endswith((".d.ts", ".test.ts")):
            continue
        path = Path(name)
        bench = "/".join(path.parts[:3]) + "/"
        load = re.compile(rf"[\"'`/]{re.escape(path.stem)}(?:\.[cm]?[jt]s)?[\"'`]")
        loaded = any(
            name in text or (other.startswith(bench) and load.search(text))
            for other, text in sources.items()
            if other != name
        )
        stem = re.search(rf"\b{re.escape(path.stem)}\b", nightly) and bench == "js/net/bench/"
        if not (loaded or stem or str(path.relative_to("js")) in reached):
            orphans[f"script {name}"] = name
    for name in tracked(root, "*.test.py", "*.test.sh", "*.browser.ts"):
        file = Path(name).name
        if not any(file in text for other, text in sources.items() if other != name):
            orphans[f"script {name}"] = name

    errors = []
    for name, text in tracked(root, "*justfile", "*.sh", ".github/workflows/*.yml", "*package.json").items():
        for match in BUN_TEST.finditer(text):
            for word in match.group(1).split():
                if BUN_FILE.search(word) and not word.startswith(("./", "/", "-", "$", "{")):
                    errors.append(f"{name}: bun test {word} is a substring filter; prefix the file path with ./")
    return orphans, errors


def allowlist(root: Path) -> tuple[dict[str, str], list[str]]:
    path = "sh/gh/test-inventory.allow"
    entries, errors = {}, []
    for number, line in enumerate((root / path).read_text().splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        parts = line.split()
        if len(parts) != 3:
            errors.append(f"{path}:{number}: expected `<kind> <name> <quest>`")
            continue
        kind, name, quest = parts
        if not (quest.startswith("/quest/") and (root / quest[1:]).is_file()):
            errors.append(f"{path}:{number}: {quest} is not a quest in this tree")
        entries[f"{kind} {name}"] = f"{path}:{number}"
    return entries, errors


def main(argv: list[str]) -> int:
    root = Path(argv[argv.index("--root") + 1]).resolve() if "--root" in argv else Path(__file__).resolve().parents[2]
    allowed, errors = allowlist(root)
    orphans, problems = inventory(root)
    errors += problems
    errors += [f"{key} has no CI caller ({where})" for key, where in sorted(orphans.items()) if key not in allowed]
    errors += [
        f"{where}: {key} has a CI caller; drop the entry" for key, where in allowed.items() if key not in orphans
    ]
    if errors:
        print("Test inventory failed (see the convention atop sh/gh/test-inventory.py):", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
