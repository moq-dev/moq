#!/usr/bin/env python3
"""Hold quest.toml's tasks to the sh/dispatch.sh modules they cache.

A local `just check` reuses a task's pass while the files its digest reads are
unchanged, so tasks run with --only must cover their whole module. For tasks
selected by tag, the union of their inputs must cover it.
"""

import functools
import json
import re
import subprocess
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Each dispatch module that runs as quest.toml tasks, and those tasks.
MODULES = {
    "js": ["js-check", "js-test", "js-doc"],
    "go": ["go"],
    "c": ["c"],
    "cpp": ["cpp"],
    "tooling": [],
    "biome": ["biome"],
    "markdown": ["markdown"],
    "toml": ["toml"],
    "nix": ["nix"],
    "justfile": ["justfile"],
    "shell": ["shell"],
}


@functools.cache
def pattern(glob):
    """A quest.toml path pattern as a regex: a trailing `/` names a directory, `**` any depth, `*` one segment."""
    out = ""
    for part in re.split(r"(\*\*/|\*\*|\*)", glob):
        out += {"**/": "(?:.*/)?", "**": ".*", "*": "[^/]*"}.get(part, re.escape(part))
    return re.compile(out + (".*" if glob.endswith("/") else ""))


def scopes():
    """Each module's selection patterns from the dispatcher, its `full=` widening included."""
    text = (ROOT / "sh/dispatch.sh").read_text()
    found = {}
    for name in MODULES:
        match = re.search(rf"^module {name} '([^']*)'((?:[^\n]*\\\n)*[^\n]*)", text, re.M)
        assert match, name
        found[name] = [match.group(1)]
        if full := re.search(r"full='([^']*)'", match.group(2)):
            found[name].append(full.group(1))
    return found


class QuestTasksTest(unittest.TestCase):
    def setUp(self):
        self.tests = tomllib.loads((ROOT / "quest.toml").read_text())["tests"]
        self.tooling = [name for name, test in self.tests.items() if "tooling" in test.get("tags", [])]
        self.repo = tomllib.loads((ROOT / "quest.toml").read_text()).get("repo", {})
        self.files = subprocess.run(
            ["git", "ls-files"], cwd=ROOT, check=True, capture_output=True, text=True
        ).stdout.splitlines()
        self.packages = json.loads((ROOT / "package.json").read_text())["workspaces"]

    def covers(self, task, path):
        """Whether the task's digest reads the path: a file its globs name, or one in a JS package it runs."""
        test = self.tests[task]
        if "paths" not in test and "workspace" not in test:
            return True
        globs = test.get("paths", []) + test.get("inputs", []) + self.repo.get("invalidate_all", [])
        if any(pattern(glob).fullmatch(path) for glob in globs):
            return True
        return test.get("workspace") == "js" and self.owner(path) not in (None, *test.get("exclude_units", []))

    def owner(self, path):
        """The name of the innermost JS package holding the path, if any."""
        directories = [p for p in self.packages if path.startswith(p + "/")]
        if not directories:
            return None
        return json.loads((ROOT / max(directories, key=len) / "package.json").read_text())["name"]

    def left_out(self, task, path):
        """Whether the path lies in a JS package the task excludes, which another task reads."""
        return self.owner(path) in self.tests[task].get("exclude_units", [])

    def uncovered(self, tasks, scope, skip=lambda task, path: False):
        return [
            path
            for path in self.files
            if any(re.search(s, path) for s in scope)
            # flake.nix and flake.lock reach every task through the dev shell's derivation.
            and path not in ("flake.nix", "flake.lock")
            and not any(skip(task, path) or self.covers(task, path) for task in tasks)
        ]

    def test_each_task_reads_what_selects_its_module(self):
        for module, scope in scopes().items():
            for task in MODULES[module]:
                with self.subTest(module=module, task=task):
                    self.assertIn(task, self.tests)
                    self.assertEqual(self.uncovered([task], scope, self.left_out), [])
            with self.subTest(module=module):
                tasks = self.tooling if module == "tooling" else MODULES[module]
                self.assertEqual(self.uncovered(tasks, scope), [])

    def test_tooling_matches_queue(self):
        queue = (ROOT / "sh/gh/test.txt").read_text().splitlines()
        expected = []
        for command in queue:
            if command.startswith("bun test "):
                expected.extend(f"bun test {path}" for path in command.split()[2:])
            elif command == "python3 sh/coverage-tables.test.py":
                # xtask installs the parser before running the queue inventory.
                expected.append(f"uv run --no-project python sh/js/install.py frozen && {command}")
            else:
                expected.append(command)
        self.assertCountEqual([self.tests[name]["run"] for name in self.tooling], expected)
        for name in self.tooling:
            with self.subTest(task=name):
                test = self.tests[name]
                script = test["run"].split()[-1].removeprefix("./")
                self.assertIn(script, self.files)
                self.assertTrue(self.covers(name, script), script)

    def test_the_queue_regenerates_every_standalone_lock(self):
        generated = tomllib.loads((ROOT / "quest.toml").read_text())["land"]["generated"]["paths"]
        locks = [path for path in self.files if path.endswith("/Cargo.lock")]
        self.assertCountEqual(generated, ["rs/Cargo.nix", *locks])

    def test_every_task_has_a_module(self):
        self.assertEqual(set(self.tests), set(self.tooling) | {task for tasks in MODULES.values() for task in tasks})

    def test_a_missing_path_is_caught(self):
        # The check itself: dropping go/ from the go task leaves its files uncovered.
        self.tests["go"] = dict(self.tests["go"], paths=[p for p in self.tests["go"]["paths"] if p != "go/"])
        self.assertTrue(any(path.startswith("go/") for path in self.uncovered(["go"], scopes()["go"])))
        # And for a JS task, dropping an input no package owns.
        self.tests["js-check"] = dict(self.tests["js-check"], inputs=["package.json"])
        self.assertIn("test/tsconfig.json", self.uncovered(["js-check"], scopes()["js"]))

    def test_patterns(self):
        self.assertTrue(pattern("rs/**/*.json").fullmatch("rs/a/b/c.json"))
        self.assertTrue(pattern("**/*.md").fullmatch("README.md"))
        self.assertFalse(pattern("test/*.*").fullmatch("test/lib/x.ts"))
        self.assertTrue(pattern("sh/js/").fullmatch("sh/js/a/b.py"))
        self.assertTrue(pattern("js/*/bench/").fullmatch("js/net/bench/a.ts"))


if __name__ == "__main__":
    unittest.main()
