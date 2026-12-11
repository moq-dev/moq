#!/usr/bin/env python3
"""Hold quest.toml's tasks to the sh/dispatch.sh modules they cache.

A local `just check` reuses a task's pass while the files its digest reads are
unchanged, so each task must read at least every file that selects its module:
otherwise an edit that selects the module would reuse a pass recorded before it.
"""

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
    "tooling": ["tooling"],
    "biome": ["biome"],
    "markdown": ["markdown"],
    "toml": ["toml"],
    "nix": ["nix"],
    "justfile": ["justfile"],
    "shell": ["shell"],
}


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
        self.repo = tomllib.loads((ROOT / "quest.toml").read_text()).get("repo", {})
        self.files = subprocess.run(
            ["git", "ls-files"], cwd=ROOT, check=True, capture_output=True, text=True
        ).stdout.splitlines()
        self.packages = json.loads((ROOT / "package.json").read_text())["workspaces"]

    def uncovered(self, task, scope):
        test = self.tests[task]
        if "paths" not in test:
            return []
        globs = [pattern(g) for g in test["paths"] + test.get("inputs", []) + self.repo.get("invalidate_all", [])]
        owned = self.packages if test.get("workspace") == "js" else []
        excluded = {
            p for name in test.get("exclude_units", []) for p in self.packages if self.package_name(p) == name
        }
        return [
            path
            for path in self.files
            if any(re.search(s, path) for s in scope)
            # flake.nix and flake.lock reach every task through the dev shell's derivation.
            and path not in ("flake.nix", "flake.lock")
            and not any(path.startswith(p + "/") and p not in excluded for p in owned)
            and not any(g.fullmatch(path) for g in globs)
        ]

    def package_name(self, directory):
        return json.loads((ROOT / directory / "package.json").read_text())["name"]

    def test_each_task_reads_what_selects_its_module(self):
        for module, scope in scopes().items():
            for task in MODULES[module]:
                with self.subTest(module=module, task=task):
                    self.assertIn(task, self.tests)
                    self.assertEqual(self.uncovered(task, scope), [])

    def test_every_task_has_a_module(self):
        self.assertEqual(set(self.tests), {task for tasks in MODULES.values() for task in tasks})

    def test_a_missing_path_is_caught(self):
        # The check itself: dropping go/ from the go task leaves its files uncovered.
        self.tests["go"] = dict(self.tests["go"], paths=[p for p in self.tests["go"]["paths"] if p != "go/"])
        self.assertTrue(any(path.startswith("go/") for path in self.uncovered("go", scopes()["go"])))

    def test_patterns(self):
        self.assertTrue(pattern("rs/**/*.json").fullmatch("rs/a/b/c.json"))
        self.assertTrue(pattern("**/*.md").fullmatch("README.md"))
        self.assertFalse(pattern("test/*.*").fullmatch("test/lib/x.ts"))
        self.assertTrue(pattern("sh/js/").fullmatch("sh/js/a/b.py"))
        self.assertTrue(pattern("js/*/bench/").fullmatch("js/net/bench/a.ts"))


if __name__ == "__main__":
    unittest.main()
