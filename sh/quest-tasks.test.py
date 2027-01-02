#!/usr/bin/env python3
"""Hold quest.toml's tasks to the sh/dispatch.d/ modules they cache.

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

import yaml

ROOT = Path(__file__).resolve().parent.parent

# Each dispatch module that runs as quest.toml tasks, and those tasks, by the file registering it.
# sh/gh/tooling-tests.py runs this test for a changed script it names, so name each in full.
DOMAINS = {
    "sh/dispatch.d/rust.sh": {"standalone_locks": ["standalone_locks"]},
    "sh/dispatch.d/js.sh": {
        "js": ["js-check", "js-test", "js-static"],
        "js_static": ["js-static"],
        "js_doc": ["js-doc"],
        "biome": ["biome"],
        "dead_code": ["dead_code"],
    },
    "sh/dispatch.d/ffi.sh": {"go": ["go"], "c": ["c"], "cpp": ["cpp"], "py": ["py"], "kt": ["kt"]},
    "sh/dispatch.d/rattle.sh": {
        "rattle": ["rattle"],
        # Dispatch names the tasks a diff reaches; test_each_miri_task_reads_its_harness holds them.
        "rattle_miri": [
            "rattle_miri_parity",
            "rattle_miri_live_cases",
            "rattle_miri_cache_cases",
            "rattle_miri_route_cases",
            "rattle_miri_bridge_cases",
            "rattle_miri_ietf_cases",
            "rattle_miri_lite07_cases",
            "rattle_miri_lite08_cases",
            "rattle_miri_moq_host",
        ],
    },
    "sh/dispatch.d/gh.sh": {"tooling": []},
    "sh/dispatch.d/docs.sh": {"markdown": ["markdown"]},
    "sh/dispatch.d/nix.sh": {"nix": ["nix"]},
    "sh/dispatch.d/lint.sh": {"toml": ["toml"], "justfile": ["justfile"], "shell": ["shell"]},
}
# One module and task per proof. Only Verus uses the build closure for selection too.
PROOFS = [
    tuple(proof) for proof in re.findall(r"^proof (\w+) ([\w-]+)", (ROOT / "sh/dispatch.d/proofs.sh").read_text(), re.M)
]
DOMAINS["sh/dispatch.d/proofs.sh"] = {"agda": ["agda"]} | {
    name: [name] for name in (f"{kind}_{crate.replace('-', '_')}" for kind, crate in PROOFS)
}
MODULES = {module: tasks for modules in DOMAINS.values() for module, tasks in modules.items()}


@functools.cache
def pattern(glob):
    """A quest.toml path pattern as a regex: a trailing `/` names a directory, `**` any depth, `*` one segment."""
    out = ""
    for part in re.split(r"(\*\*/|\*\*|\*)", glob):
        out += {"**/": "(?:.*/)?", "**": ".*", "*": "[^/]*"}.get(part, re.escape(part))
    return re.compile(out + (".*" if glob.endswith("/") else ""))


def scopes():
    """Each module's selection patterns from the dispatcher, its `full=` widening included."""
    found = {}
    for path, modules in DOMAINS.items():
        text = (ROOT / path).read_text()
        if path in ("sh/dispatch.d/proofs.sh", "sh/dispatch.d/rattle.sh"):
            script = r"""
                module() {
                    printf '%s\t%s\n' "$1" "$2"
                    for arg; do
                        if [[ $arg == full=* ]]; then printf '%s\t%s\n' "$1" "${arg#full=}"; fi
                    done
                }
                source "$1"
            """
            listed = subprocess.run(["bash", "-euc", script, "_", path], cwd=ROOT, check=True, capture_output=True)
            for line in listed.stdout.decode().splitlines():
                name, scope = line.split("\t")
                if name != "rattle_miri":
                    found.setdefault(name, []).append(scope)
            assert found.keys() >= modules.keys() - {"rattle_miri"}, path
            continue
        for name in modules:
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
            # flake.nix and flake.lock reach every task through the dev shell's derivation, but a proof
            # runs in a flake output of its own, which that derivation does not cover.
            and (
                path not in ("flake.nix", "flake.lock")
                or not DOMAINS["sh/dispatch.d/proofs.sh"].keys().isdisjoint(tasks)
            )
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

    def test_each_miri_task_reads_its_harness(self):
        # Exactly the crates whose change dispatch runs it for, so no cached pass covers a harness that did not run.
        def harnesses(*crates, miri=False):
            command = ["bash", "sh/rattle-rust.sh", *(["miri"] if miri else []), "--list", *crates]
            return subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True).stdout.split()

        tasks = MODULES["rattle_miri"]
        self.assertCountEqual([f"rattle_miri_{harness}" for harness in harnesses()], tasks)
        crates = sorted(path.parent.name for path in (ROOT / "rattle").glob("*/snek.toml"))
        reached = {crate: {f"rattle_miri_{harness}" for harness in harnesses(crate)} for crate in crates}
        self.assertEqual(harnesses(), harnesses(miri=True))
        self.assertEqual(harnesses("moq_host"), ["moq_host"])
        for ported in (ROOT / "rattle").glob("*/ported.txt"):
            # Reaching a port must run the agreement tests against the Rust that ships.
            self.assertIn("rattle_miri_parity", reached[ported.parent.name])
        self.assertEqual(reached["kio"], set(tasks))
        self.assertEqual(reached["lite08_cases"], {"rattle_miri_lite08_cases"})
        for crate in crates:
            with self.subTest(crate=crate):
                source = f"rattle/{crate}/snek.toml"
                self.assertEqual({task for task in tasks if self.covers(task, source)}, reached[crate])
        for task in tasks:
            with self.subTest(task=task):
                harness = task.removeprefix("rattle_miri_")
                self.assertEqual(self.tests[task]["run"], f"bash sh/local.sh just rattle-rust miri {harness}")
                self.assertEqual(harnesses(harness, miri=True), [harness])
                manifest = f"rattle/{harness}/Cargo.toml"
                self.assertTrue(self.covers("rattle", manifest))
                manifest_doc = tomllib.loads((ROOT / manifest).read_text())
                deps = manifest_doc.get("dev-dependencies", {})
                self.assertEqual(self.covers(task, "rattle/test-support/src/lib.rs"), "rattle-test-support" in deps)
                build_deps = manifest_doc.get("build-dependencies", {})
                self.assertIn("rattle-harness-build", build_deps)
                self.assertTrue(self.covers(task, "rattle/harness-build/src/lib.rs"))
                self.assertTrue(self.covers(task, "rattle/harness-build/Cargo.toml"))
                self.assertTrue(self.covers("rattle", "rattle/harness-build/src/lib.rs"))
                for test in (ROOT / manifest).parent.joinpath("tests").rglob("*.rs"):
                    for fixture in re.findall(r'fixture!\("([^"]+)"\)', test.read_text()):
                        self.assertTrue(self.covers(task, fixture), fixture)
                        self.assertTrue(self.covers("rattle", fixture), fixture)
                # What selects every harness. The dev shell's derivation leaves out the nightly the flake pins.
                inputs = self.tests[task]["paths"] + self.tests[task]["inputs"]
                self.assertLessEqual(
                    {
                        "snek.toml",
                        "rattle/Cargo.toml",
                        "rattle/Cargo.lock",
                        "rattle/harness-build/",
                        "sh/rattle-rust.sh",
                        "flake.nix",
                        "flake.lock",
                    },
                    set(inputs),
                )

    def test_tooling_matches_queue(self):
        # The queue runs every test sh/gh/tooling-tests.py finds; together the grouped tasks run the same.
        def listed(*group):
            command = ["python3", "sh/gh/tooling-tests.py", "--list", *group]
            return subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True).stdout.splitlines()

        grouped = []
        for name in self.tooling:
            with self.subTest(task=name):
                self.assertEqual(self.tests[name]["run"], f"just gh test --all {name}")
                tests = listed(name)
                grouped += tests
                scripts = [test.split()[-1].removeprefix("./") for test in tests]
                self.assertEqual([script for script in scripts if not self.covers(name, script)], [])
        self.assertCountEqual(grouped, listed())

    def test_the_queue_regenerates_every_standalone_lock(self):
        generated = tomllib.loads((ROOT / "quest.toml").read_text())["land"]["generated"]["paths"]
        locks = [path for path in self.files if path.endswith("/Cargo.lock")]
        self.assertCountEqual(generated, locks)

    def test_only_stale_locks_regenerate_after_a_failed_build(self):
        generated = tomllib.loads((ROOT / "quest.toml").read_text())["land"]["generated"]
        self.assertEqual(generated["on_failure_units"], ["standalone_locks"])

    def test_every_task_has_a_module(self):
        self.assertEqual(set(self.tests), set(self.tooling) | {task for tasks in MODULES.values() for task in tasks})

    def test_a_missing_path_is_caught(self):
        # The check itself: dropping go/ from the go task leaves its files uncovered.
        self.tests["go"] = dict(self.tests["go"], paths=[p for p in self.tests["go"]["paths"] if p != "go/"])
        self.assertTrue(any(path.startswith("go/") for path in self.uncovered(["go"], scopes()["go"])))
        # And for a JS task, dropping an input no package owns.
        self.tests["js-check"] = dict(self.tests["js-check"], inputs=["package.json"])
        self.assertIn(
            "vectors/cache-oracle/cases/aborted_copy_unfed.json", self.uncovered(["js-check"], scopes()["js"])
        )

    def test_patterns(self):
        self.assertTrue(pattern("rs/**/*.json").fullmatch("rs/a/b/c.json"))
        self.assertTrue(pattern("**/*.md").fullmatch("README.md"))
        self.assertFalse(pattern("test/*.*").fullmatch("test/lib/x.ts"))
        self.assertTrue(pattern("sh/js/").fullmatch("sh/js/a/b.py"))
        self.assertTrue(pattern("js/*/bench/").fullmatch("js/net/bench/a.ts"))

    def test_binding_tasks_cover_moq_ffi_workspace_closure(self):
        metadata = json.loads(
            subprocess.run(
                ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
        )
        packages = {package["name"]: package for package in metadata["packages"]}
        closure = set()
        pending = ["moq-ffi"]
        while pending:
            name = pending.pop()
            if name in closure:
                continue
            closure.add(name)
            pending.extend(
                dependency["name"]
                for dependency in packages[name]["dependencies"]
                if dependency["name"] in packages and dependency.get("kind") != "dev"
            )
        for task in ("go", "c", "cpp", "py", "kt"):
            with self.subTest(task=task):
                self.assertNotIn("rs/", self.tests[task].get("inputs", []))
                for name in closure:
                    manifest = Path(packages[name]["manifest_path"]).resolve().relative_to(ROOT)
                    crate = manifest.parent.as_posix() + "/Cargo.toml"
                    self.assertTrue(self.covers(task, crate), f"{task} omits {crate}")

    def test_proofs_follow_their_cargo_closure(self):
        def metadata(manifest):
            command = [
                "cargo",
                "metadata",
                "--locked",
                "--no-deps",
                "--format-version",
                "1",
                "--manifest-path",
                manifest,
            ]
            result = subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True)
            return json.loads(result.stdout)["packages"]

        workspace = {str(Path(package["manifest_path"]).parent): package for package in metadata("Cargo.toml")}
        selected = scopes()
        for kind, crate in PROOFS:
            name = f"{kind}_{crate.replace('-', '_')}"
            root = workspace[str(ROOT / "rs" / crate)]
            if kind == "verus":
                # The verify package builds the crate's sources against dependencies of its own.
                (manifest,) = (
                    path for path in self.files if re.fullmatch(rf"rs/{crate}/verify[^/]*/Cargo\.toml", path)
                )
                (root,) = metadata(manifest)
            closure = {str(ROOT / "rs" / crate)}
            pending = [root]
            while pending:
                for dependency in pending.pop()["dependencies"]:
                    path = dependency.get("path")
                    if path and dependency["kind"] != "dev" and path not in closure:
                        closure.add(path)
                        pending.append(workspace[path])
            directories = {Path(path).relative_to(ROOT).as_posix() for path in closure}
            with self.subTest(proof=name):
                # Only Verus selects on a dependency edit. Both task keys must
                # cover the whole closure when a proof runs.
                chosen = {
                    path.removesuffix("/Cargo.toml")
                    for path in self.files
                    if re.fullmatch(r"rs/.*/Cargo\.toml", path)
                    and "/verify" not in path
                    and any(re.search(scope, path) for scope in selected[name])
                }
                self.assertEqual(chosen, directories if kind == "verus" else {f"rs/{crate}"})
                shared = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml", "rs/manual.just"]
                shared += ["flake.nix", "flake.lock", f"nix/{kind}.nix"]
                sources = [f"{directory}/{file}" for directory in directories for file in ("src/lib.rs", "build.rs")]
                for path in shared + sources + [f"{directory}/Cargo.toml" for directory in directories]:
                    if kind == "verus":
                        self.assertTrue(any(re.search(scope, path) for scope in selected[name]), path)
                    self.assertTrue(self.covers(name, path), path)

    def test_scheduled_checks_cover_what_main_defers(self):
        def workflow(name):
            return yaml.load((ROOT / f".github/workflows/{name}.yml").read_text(), Loader=yaml.BaseLoader)

        def scheduled(name):
            caller = workflow(name)
            self.assertTrue(caller["on"]["schedule"])
            return caller["jobs"]

        nightly = scheduled("nightly")
        weekly = scheduled("weekly")
        suite = workflow("suite-tests")["jobs"]
        for caller, tier, expected in (
            (nightly, "nightly", {"biome", "js dead-code"}),
            (weekly, "weekly", {"rattle-rust miri"}),
        ):
            self.assertEqual(caller["tests"]["uses"], "./.github/workflows/suite-tests.yml")
            self.assertEqual(caller["tests"]["with"]["tier"], tier)
            self.assertEqual(suite[tier]["if"], f"inputs.tier == '{tier}'")
            rows = suite[tier]["strategy"]["matrix"]["include"]
            self.assertLessEqual(expected, {recipe.strip() for row in rows for recipe in row["recipe"].split(",")})
            self.assertTrue(
                any(
                    step.get("env", {}).get("RECIPES") == "${{ matrix.recipe }}"
                    and 'just gh recipes "$RECIPES"' in step["run"]
                    for step in suite[tier]["steps"]
                )
            )

        self.assertEqual(nightly["features"]["uses"], "./.github/workflows/features.yml")
        self.assertIn("isolated", json.loads(nightly["features"]["with"]["shards"]))
        features = workflow("features")["jobs"]["features"]
        self.assertEqual(features["strategy"]["matrix"]["shard"], "${{ fromJSON(inputs.shards) }}")
        commands = [step["run"] for step in features["steps"] if "run" in step]
        self.assertLess(
            next(i for i, cmd in enumerate(commands) if "cargo hakari disable" in cmd),
            next(i for i, cmd in enumerate(commands) if 'just rs features "$SHARD"' in cmd),
        )

        self.assertEqual(weekly["kani"]["uses"], "./.github/workflows/suite-kani.yml")
        kani = workflow("suite-kani")["jobs"]["kani"]
        self.assertCountEqual(kani["strategy"]["matrix"]["crate"], [crate for kind, crate in PROOFS if kind == "kani"])
        self.assertTrue(
            any(
                step.get("env", {}).get("CRATE") == "${{ matrix.crate }}" and 'just rs kani "$CRATE"' in step["run"]
                for step in kani["steps"]
            )
        )
        interop = scheduled("interop")["interop"]
        self.assertTrue(any(step.get("run", "").endswith("just test interop --all") for step in interop["steps"]))
        for name in MODULES["rattle_miri"] + [name for name in MODULES if name.startswith("kani_")]:
            self.assertEqual(self.tests[name]["tier"], "weekly", name)
        self.assertEqual(self.tests["dead_code"]["tier"], "nightly")

    def test_every_proof_recipe_has_a_module(self):
        manual = (ROOT / "rs/manual.just").read_text()
        for kind, recipe in (("kani", "kani"), ("verus", "verify")):
            with self.subTest(kind=kind):
                crates = re.search(rf'^{recipe} crate="":\n(?:    .*\n)*?    crates=\((.*)\)', manual, re.M)
                self.assertIsNotNone(crates)
                self.assertCountEqual(crates.group(1).split(), [crate for each, crate in PROOFS if each == kind])
                for crate in crates.group(1).split():
                    task = self.tests[f"{kind}_{crate.replace('-', '_')}"]
                    self.assertEqual(
                        task["run"], f"bash sh/local.sh nix develop .#{kind} --command just rs {recipe} {crate}"
                    )
        # A crate with a harness or a verify package of its own is registered.
        verified = {
            path.split("/")[1] for path in self.files if re.fullmatch(r"rs/[^/]+/verify[^/]*/Cargo\.toml", path)
        }
        self.assertEqual(verified, {crate for kind, crate in PROOFS if kind == "verus"})
        harnesses = subprocess.run(
            ["git", "grep", "-lF", "#[kani::proof]", "--", "rs/*.rs"],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.splitlines()
        self.assertEqual(
            {path.split("/")[1] for path in harnesses}, {crate for kind, crate in PROOFS if kind == "kani"}
        )


if __name__ == "__main__":
    unittest.main()
