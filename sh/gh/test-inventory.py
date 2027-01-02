"""Fail when an opt-in test or benchmark breaks the convention that names its CI caller.

nextest, `bun test`, and pytest discover ordinary tests themselves; these run
only when something names them:

- an `#[ignore]` Rust test names the `just` recipe that runs it in its reason,
  as in `#[ignore = "needs Bun; run by just test interop"]`, and CI calls that
  recipe; a test named `benchmark_*` may instead be selected by a `test(...)`
  filter beside its `-p PACKAGE` in a Nightly group (sh/gh/nightly.sh);
- a Cargo bench target is in a run sh/gh/benches.py finds for a Nightly group a
  workflow calls, by `--bench NAME` beside its `-p PACKAGE` or `--manifest-path`,
  or is one sh/rs/instructions.sh counts, which CI calls as `just rs instructions`;
- a JS bench script (`js/*/bench/*.ts`) is in such a run, or is named by its
  full path (as benches.py names those run only by hand), by the bench that
  loads it, or by a recipe CI calls;
- a cargo-fuzz target is in a fuzz job's `matrix.target`;
- a standalone test script (`*.test.py`, `*.test.sh`, `*.browser.ts`, or a
  `*.test.ts` no package's `bun test` script discovers) is one
  sh/gh/tooling-tests.py finds, or is named by some justfile, workflow, or
  script, by path or by a file name no other test shares.

CI calls a recipe that a workflow step, a workflow matrix's `recipe:`, or a
Nightly group names as `just MODULE RECIPE` outside a comment or `--no-run`
build, and every recipe such a recipe names the same way. A local-only target
needs an entry in test-inventory.allow naming the quest that owns it.

The convention trusts what it reads: it does not check that a named recipe's
filter selects the test, and a recipe that runs tests but that CI never calls
goes unreported.

Scripted Bun test files need `./` or `/`: a bare path is a substring filter
that also runs same-named tests in generated trees.

`--root DIR` checks another tree, for the tests.
"""

import json
import os
import re
import subprocess
import sys
import tomllib
from collections import Counter
from pathlib import Path

import yaml
from benches import counted

NIGHTLY = "sh/gh/nightly.sh"
IGNORE = re.compile(r'^[ \t]*#\[ignore(?:\s*=\s*"((?:[^"\\]|\\.)*)")?\]', re.M)
# The test an attribute marks; a macro's `fn $name` goes by its enclosing module.
FUNCTION = re.compile(r"\bfn\s+(\$?\w+)")
MODULE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*\{", re.M)
CALL = re.compile(r"\bjust[ \t]+\"?([\w-]+)\"?(?:[ \t]+\"?([\w-]+)\"?)?")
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
    """`MODULE RECIPE` or a root `RECIPE`; a module with no such recipe names nothing."""
    if f"{first}::{second}" in bodies:
        return f"{first}::{second}"
    return "" if any(name.startswith(f"{first}::") for name in bodies) else first


def commands(text: str) -> list[str]:
    """A script's command lines: continuations joined, comments and `--no-run` builds
    dropped, and a `for VAR in WORDS` loop's `$VAR` expanded."""
    found, loops = [], {}
    for line in re.sub(r"\\\n\s*", " ", text).splitlines():
        if line.lstrip().startswith("#") or "--no-run" in line:
            continue
        if loop := re.search(r"\bfor (\w+) in ([^;]+); do\b", line):
            loops[loop[1]] = loop[2].split()
        variables = [name for name in loops if re.search(rf"\$\{{?{name}\b", line)]
        found += (
            [re.sub(rf"\$\{{?{variables[0]}\}}?", value, line) for value in loops[variables[0]]]
            if variables
            else [line]
        )
    return found


def listed(root: Path, script: str) -> list[str]:
    """What a discovery script of this tree prints under --list, by line."""
    command = [sys.executable, script, "--list"]
    return subprocess.run(command, cwd=root, check=True, stdout=subprocess.PIPE, text=True).stdout.splitlines()


def groups(nightly: str, scheduled: set[str]) -> str:
    """The parts of nightly.sh outside its `case` branches or in a scheduled group."""
    kept, labels = [], None
    for line in nightly.splitlines():
        if branch := re.fullmatch(r"    ([\w-]+(?: \| [\w-]+)*)\)", line):
            labels = set(branch[1].split(" | "))
        elif line.strip() == ";;":
            labels = None
        elif labels is None or labels & scheduled:
            kept.append(line)
    return "\n".join(kept)


def called(texts: list[str], bodies: dict[str, str]) -> set[str]:
    """The recipes the texts name, and every recipe those name in turn."""
    pending, seen = list(texts), set()
    while pending:
        text = "\n".join(commands(pending.pop()))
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
    # The Nightly groups a workflow runs.
    scheduled = set(re.findall(r"\bgh nightly ([\w-]+)", "\n".join(map("\n".join, map(commands, workflows.values())))))
    nightly = groups((root / NIGHTLY).read_text(), scheduled)
    runs = [run.split("\t") for run in listed(root, "sh/gh/benches.py")]
    runs = [run for run in runs if run[0] in scheduled]
    timed = [" ".join(run[2:]) for run in runs if run[0] != "js"]
    scripts_timed = {"js/{}/bench/{}.ts".format(*run[2].split("/")) for run in runs if run[0] == "js"}
    ci = called([*workflows.values(), nightly], bodies)
    # `ts-parallel` dispatches its case table from a shell script. Follow that
    # script so ignored tests named by a case remain visible to inventory.
    if any(name.endswith("::ts-parallel") for name in ci):
        parallel = root / "test/ts/parallel.sh"
        if parallel.is_file():
            ci |= called([parallel.read_text(errors="replace")], bodies)
    lines = commands(nightly)
    manifests = tracked(root, "Cargo.toml", "*/Cargo.toml")
    packages = {
        str(Path(name).parent): manifest["package"]["name"]
        for name, manifest in ((name, tomllib.loads(text)) for name, text in manifests.items())
        if "package" in manifest
    }

    def package(path: str) -> str:
        return next((packages[str(parent)] for parent in Path(path).parents if str(parent) in packages), "")

    def selects(line: str, name: str, manifest: str) -> bool:
        path = rf"|--manifest-path {re.escape(str(root / manifest))}" if manifest else ""
        return bool(re.search(rf"(-p|--package) {re.escape(name)}(\s|$){path}", line))

    orphans: dict[str, str] = {}
    for name, text in tracked(root, "*.rs").items():
        if "#[ignore" not in text:
            continue
        for match in IGNORE.finditer(text):
            function = FUNCTION.search(text, match.end())
            if not function:
                continue
            test = function.group(1)
            if test.startswith("$"):
                test = ([module.group(1) for module in MODULE.finditer(text, 0, match.start())] or [test])[-1]
            reason = match.group(1) or ""
            # nextest's `test(NAME)` selects every test whose path contains NAME.
            crate = package(name)
            benched = test.startswith("benchmark_") and any(
                selects(line, crate, "") and any(f in test for f in re.findall(r"test\(=?(?:\w+::)*(\w+)\)", line))
                for line in lines
            )
            if not benched and not any(resolve(*call, bodies) in ci for call in CALL.findall(reason)):
                orphans[f"ignore {name}::{test}"] = f"{name}:{text.count(chr(10), 0, match.start()) + 1}"

    exempt = counted(root) if "rs::instructions" in ci else set()
    for crate, target, manifest in bench_targets(root, manifests):
        if (crate, target) in exempt:
            continue
        bench = re.compile(rf"--bench {re.escape(target)}(\s|$)")
        if not any(selects(line, crate, manifest) and bench.search(line) for line in timed):
            orphans[f"bench {crate}::{target}"] = manifest

    fuzzed = set()
    for text in workflows.values():
        # Parsing YAML is most of this script's time, and a fuzz job names itself.
        if "fuzz" not in text:
            continue
        for job in (yaml.safe_load(text) or {}).get("jobs", {}).values():
            matrix = (job.get("strategy") or {}).get("matrix") or {}
            if isinstance(matrix, dict) and "fuzz" in json.dumps(job.get("steps", [])):
                fuzzed.update(matrix.get("target") or [])
                fuzzed.update(entry.get("target") for entry in matrix.get("include") or [])
    for name in tracked(root, "fuzz/fuzz_targets/*/*.rs"):
        if Path(name).stem not in fuzzed:
            orphans[f"fuzz {Path(name).stem}"] = name

    sources = tracked(
        root, "sh/gh/*.txt", "*justfile", "*.just", "*.sh", "*.py", "*.ts", "*.mts", "*.js", "*.yml", "*package.json"
    )
    # Recipes and scripts first: they name most tests, and a search stops at the first that does.
    sources = dict(sorted(sources.items(), key=lambda source: source[0].endswith((".ts", ".mts", ".js", ".py"))))
    reached = "\n".join(bodies[name] for name in ci)
    for name in tracked(root, "js/*/bench/*.ts", "js/*/bench/**/*.ts"):
        if name.endswith((".d.ts", ".test.ts")):
            continue
        path = Path(name)
        if name in scripts_timed or str(path.relative_to("js")) in reached:
            continue
        bench = "/".join(path.parts[:3]) + "/"
        load = re.compile(rf"[\"'`/]{re.escape(path.stem)}(?:\.[cm]?[jt]s)?[\"'`]")
        loaded = any(
            name in text or (other.startswith(bench) and load.search(text))
            for other, text in sources.items()
            if other != name
        )
        if not loaded:
            orphans[f"script {name}"] = name
    # A package whose own `bun test` script runs, or a Worker sh/js/workers.sh tests by
    # its lockfile once it has a `src/*.test.ts`, discovers every `*.test.ts` under it.
    discovering = [
        str(Path(name).parent)
        for name, text in tracked(root, "*/package.json").items()
        if "bun test" in json.dumps(json.loads(text).get("scripts", {}))
    ] + [
        str(Path(name).parent)
        for name in tracked(root, "*/bun.lock")
        if tracked(root, f":(glob){Path(name).parent}/src/*.test.ts")
    ]
    scripts = [
        name
        for name in tracked(root, "*.test.py", "*.test.sh", "*.browser.ts", "*.test.ts", "*.test.js")
        if not (name.endswith((".test.ts", ".test.js")) and any(name.startswith(f"{d}/") for d in discovering))
    ]
    tooling = {line.split()[-1].removeprefix("./") for line in listed(root, "sh/gh/tooling-tests.py")}
    names = Counter(Path(name).name for name in scripts)
    for name in scripts:
        if name in tooling:
            continue
        file = Path(name).name
        if not any(
            file in text and (names[file] == 1 or name in text or os.path.relpath(name, Path(other).parent) in text)
            for other, text in sources.items()
            if other != name
        ):
            orphans[f"script {name}"] = name

    errors = []
    for name, text in tracked(
        root, "sh/gh/*.txt", "*justfile", "*.just", "*.sh", ".github/workflows/*.yml", "*package.json"
    ).items():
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
