"""Exercise graph selection without installing dependencies."""

import importlib.util
import json
import multiprocessing
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest
from pathlib import Path, PureWindowsPath
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from test_env import dispatch_env

spec = importlib.util.spec_from_file_location("select_js", Path(__file__).with_name("workspace.py"))
selector = importlib.util.module_from_spec(spec)
spec.loader.exec_module(selector)


def hold_test_slot(root, started, entered, release):
    """Hold one deterministic test slot in a child process for the lock-bound test."""
    with (
        patch.object(selector, "ROOT", Path(root)),
        patch.object(selector, "test_capacity", return_value=1),
        patch.object(selector, "TEST_SLOTS", selector.SlotPool()),
    ):
        started.send(True)
        with selector.test_slot():
            entered.send(True)
            release.recv()


class SelectionTest(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.packages = {
            "js/core": {"name": "@example/core"},
            "js/view": {"name": "@example/view", "dependencies": {"@example/core": "workspace:*"}},
            "doc": {"name": "docs", "devDependencies": {"@example/view": "workspace:*"}},
            "js/bindings": {"name": "@example/bindings"},
            "test/browser": {"name": "browser", "optionalDependencies": {"@example/bindings": "workspace:*"}},
            "demo/nested": {"name": "demo", "peerDependencies": {"browser": "workspace:*"}},
        }
        for package in self.packages.values():
            if package["name"] != "@example/bindings":
                package["scripts"] = {action: "fixture" for action in ("check", "test", "build")}
        self.write()
        (self.root / "test/tsconfig.json").write_text('{"exclude":["**/dist"]}')
        (self.root / "sh/dispatch.d").mkdir(parents=True)
        (self.root / "sh/dispatch.d/js.sh").write_text("module js '^(js/|doc/|demo/|test/)'\n")

    def write(self):
        (self.root / "package.json").write_text(json.dumps({"workspaces": list(self.packages)}))
        for directory, manifest in self.packages.items():
            path = self.root / directory
            path.mkdir(parents=True, exist_ok=True)
            (path / "package.json").write_text(json.dumps(manifest))

    def plan(self, paths):
        return selector.selection(self.root, paths)

    def test_dispatcher_passes_only_js_impact_paths(self):
        sh = self.root / "sh"
        shutil.copy(selector.ROOT / "sh/dispatch.sh", sh / "dispatch.sh")
        shutil.copytree(selector.ROOT / "sh/dispatch.d", sh / "dispatch.d", dirs_exist_ok=True)
        shutil.copy(selector.ROOT / "sh/jq.sh", sh / "jq.sh")
        shutil.copy(selector.ROOT / "sh/quest.sh", sh / "quest.sh")
        shutil.copy(selector.ROOT / "sh/workers.sh", sh / "workers.sh")
        (sh / "js").mkdir()
        (sh / "js/install.py").write_text("# Dependency setup is outside this selector fixture.\n")
        (sh / "coverage-tables.py").write_text("# Coverage validation is outside this selector fixture.\n")
        snippets = self.root / "doc/lib/snippets"
        snippets.mkdir(parents=True)
        (snippets / "check.py").write_text("import pathlib, sys\npathlib.Path('checked').write_text(sys.argv[1])\n")
        tools = self.root / "tools"
        tools.mkdir()
        for command in ("bun", "uv", "quest", "nixfmt", "taplo"):
            stub = tools / command
            stub.write_text("#!/bin/sh\nexit 0\n")
            stub.chmod(0o755)
        (tools / "quest").write_text(
            '#!/bin/sh\ncase "$*" in\n'
            '  "changed --base base"|"changed --merge-base base") echo base ;;\n'
            '  "changed base") printf "%s\\n" js/auth/src/token.ts demo/pub/worker.ts quest/unrelated.md ;;\nesac\n'
        )
        just = tools / "just"
        subprocess.run(["git", "init", "--quiet", str(self.root)], check=True)
        calls = self.root / "calls"
        summary = self.root / "summary"
        with patch.dict(
            os.environ,
            CI_STRICT="1",
            CHECK_MODULES="py",
            CHECK_JOBS="invalid",
            GITHUB_ACTIONS="true",
            GITHUB_BASE_REF="missing",
            GITHUB_STEP_SUMMARY=str(summary),
        ):
            # The merge queue's path: a local run hands js to quest.toml's tasks instead.
            env = dispatch_env(
                GITHUB_ACTIONS="true",
                PATH=f"{tools}:{os.environ['PATH']}",
                ALLOW_HOST_TOOLCHAIN="1",
                SELECT_CALLS=str(calls),
            )
        for script in ("shell.sh", "large-files.sh", "text.sh"):
            path = sh / script
            path.write_text("#!/bin/sh\nexit 0\n")
            path.chmod(0o755)
        just.write_text(
            '#!/bin/sh\nif [ "$1 $2" = "js test-changed" ]; then\n'
            'printf "%s\\n" "$1 $2" > "$SELECT_CALLS"\ncat "$3" >> "$SELECT_CALLS"\nfi\n'
        )
        just.chmod(0o755)
        subprocess.run(["bash", "sh/dispatch.sh", "ci", "base"], cwd=self.root, env=env, check=True)
        self.assertEqual(calls.read_text().splitlines(), ["js test-changed", "js/auth/src/token.ts"])
        self.assertEqual((self.root / "checked").read_text(), "ts")
        self.assertFalse(summary.exists())

    def test_cli_loads_without_shadowing_standard_library_modules(self):
        result = subprocess.run(
            [sys.executable, str(Path(__file__).with_name("workspace.py")), "plan", "--all"],
            capture_output=True,
            text=True,
            check=True,
        )
        plan = json.loads(result.stdout)
        self.assertTrue(plan["all"])
        self.assertIn("@moq/auth", plan["packages"])

    def test_transitive_dependents_from_manifests(self):
        plan = self.plan(["js/core/src/deleted.ts"])
        self.assertEqual(set(plan["packages"]), {"@example/core", "@example/view", "docs"})
        self.assertFalse(plan["all"])

    def test_a_bench_selects_only_its_workspace(self):
        self.assertEqual(list(self.plan(["js/core/bench/frames.ts"])["packages"]), ["@example/core"])
        self.assertEqual(
            set(self.plan(["js/core/bench/frames.ts", "js/core/src/index.ts"])["packages"]),
            {"@example/core", "@example/view", "docs"},
        )

    def test_leaf_does_not_select_its_dependencies(self):
        self.assertEqual(list(self.plan(["doc/index.md"])["packages"]), ["docs"])

    def test_shared_and_deleted_workspaces_fall_back(self):
        for path in (
            "js/common/deps.ts",
            "js/justfile",
            "test/tsconfig.json",
            "drafts/spec.md",
            "package.json",
            "bun.lock",
            "js/removed/src/index.ts",
        ):
            with self.subTest(path=path):
                plan = self.plan([path])
                self.assertTrue(plan["all"])
                self.assertEqual(len(plan["packages"]), len(self.packages))

    def test_shared_tooling_workspace_falls_back(self):
        # Packages run its scripts by path, so its manifest dependents are not all its users.
        self.packages["js/common"] = {"name": "@example/common"}
        self.packages["demo/nested"]["devDependencies"] = {"@example/common": "workspace:*"}
        self.write()
        plan = self.plan(["js/common/package.ts"])
        self.assertTrue(plan["all"])
        self.assertEqual(len(plan["packages"]), len(self.packages))

    def test_a_lint_list_selects_no_package(self):
        self.packages["js/common"] = {"name": "@example/common"}
        self.write()
        self.assertEqual(self.plan(["js/common/no-double-cast.allow"])["packages"], {})
        self.assertEqual(
            list(self.plan(["js/common/no-double-cast.allow", "doc/index.md"])["packages"]),
            ["docs"],
        )
        # The task cache must agree, or a local check would rerun every package.
        tests = tomllib.loads((selector.ROOT / "quest.toml").read_text())["tests"]
        for task in ("js-check", "js-test", "js-doc"):
            self.assertIn(selector.LINT_LISTS, tests[task]["exclude"], task)

    def test_optional_dependency_selects_transitive_consumers(self):
        self.assertEqual(
            set(self.plan(["js/bindings/README.md"])["packages"]), {"@example/bindings", "browser", "demo"}
        )

    def test_multiple_seeds_and_empty_diff(self):
        self.assertEqual(
            set(self.plan(["doc/index.md", "test/browser/src/index.ts"])["packages"]), {"docs", "browser", "demo"}
        )
        self.assertEqual(self.plan([])["packages"], {})
        self.assertEqual(len(self.plan(None)["packages"]), len(self.packages))

    def test_manifest_changes_drive_new_dependency_edges(self):
        self.packages["doc"]["devDependencies"] = {"browser": "workspace:*"}
        self.write()
        self.assertEqual(set(self.plan(["test/browser/src/index.ts"])["packages"]), {"browser", "demo", "docs"})

    def reader(self, source):
        self.packages["js/reader"] = {"name": "reader"}
        self.write()
        (self.root / "js/reader/src").mkdir()
        (self.root / "js/reader/src/x.test.ts").write_text(source)

    def test_cross_tree_readers_without_manifest_edges(self):
        (self.root / "doc/corpus").mkdir()
        (self.root / "js/view/src").mkdir()
        (self.root / "js/view/src/index.ts").touch()
        self.reader(
            'const corpus = join(import.meta.dir, "../../../doc/corpus");\n'
            'import { view } from "../../view/src/index";\n'
            'expect(resolve("../../..", "../../../missing")).toBe(`../${name}`);\n'
        )
        self.assertEqual(self.plan(None)["inputs"], ["doc/corpus", "js/view/src/index", "missing"])
        self.assertEqual(set(self.plan(["doc/corpus/case.json"])["packages"]), {"docs", "reader"})
        self.assertEqual(set(self.plan(["js/view/src/index.ts"])["packages"]), {"@example/view", "docs", "reader"})
        self.assertEqual(list(self.plan(["doc/index.md"])["packages"]), ["docs"])
        self.assertEqual(selector.unmapped(self.root, ["doc/corpus", "js/view/src/index", "missing"]), [])

    def test_windows_separators_still_match_readers(self):
        self.reader('const corpus = join(import.meta.dir, "../../../doc/corpus");\nimport "./own";\n')
        relpath = os.path.relpath
        with patch.object(selector.os.path, "relpath", lambda *args: relpath(*args).replace("/", "\\")):
            self.assertEqual(self.plan(None)["inputs"], ["doc/corpus"])
            self.assertEqual(set(self.plan(["doc/corpus/case.json"])["packages"]), {"docs", "reader"})

    def test_the_launcher_path_keeps_its_directory_on_windows(self):
        # sh/local.sh finds local.ts by stripping its own path at the last `/`.
        with (
            patch.object(selector, "ROOT", PureWindowsPath("D:\\moq")),
            patch.object(selector, "selection", return_value={"packages": {"@example/core": {}}}),
            patch.object(selector, "launch", side_effect=SystemExit) as launch,
            patch.object(sys, "argv", ["workspace.py", "check", "--all"]),
            patch.dict(os.environ, GITHUB_ACTIONS="", LOCAL_SUPERVISED=""),
            self.assertRaises(SystemExit),
        ):
            selector.main()
        self.assertEqual(launch.call_args.args[0][:2], ["bash", "D:/moq/sh/local.sh"])

    def test_a_windows_launch_exits_with_its_childs_status(self):
        with (
            patch.object(selector.os, "name", "nt"),
            patch.object(selector.shutil, "which", return_value="bash.exe"),
            patch.object(selector.subprocess, "run", return_value=MagicMock(returncode=3)) as run,
            self.assertRaises(SystemExit) as exit,
        ):
            selector.launch(["bash", "script"])
        run.assert_called_once_with(["bash.exe", "script"])
        self.assertEqual(exit.exception.code, 3)

    def test_deleted_cross_tree_inputs_keep_their_readers(self):
        # The diff removed the directory and the file, but the reader still names them.
        self.reader(
            'const corpus = join(import.meta.dir, "../../../doc/corpus");\n'
            'import { view } from "../../view/src/index";\n'
        )
        self.assertEqual(set(self.plan(["doc/corpus/case.json"])["packages"]), {"docs", "reader"})
        self.assertEqual(set(self.plan(["js/view/src/index.ts"])["packages"]), {"@example/view", "docs", "reader"})

    def test_unowned_cross_tree_input_still_falls_back(self):
        (self.root / "rs").mkdir()
        (self.root / "rs/vectors.json").touch()
        self.reader('Bun.file(new URL("../../../rs/vectors.json", import.meta.url));\n')
        self.assertTrue(self.plan(["rs/vectors.json"])["all"])
        with self.assertRaisesRegex(RuntimeError, "rs/vectors.json"):
            self.calls(["js/reader/src/x.test.ts"])

    def test_repository_inputs_reach_their_readers(self):
        plan = selector.selection(selector.ROOT, ["doc/concept/audio-jitter/fixed.json"])
        self.assertIn("@moq/hang", plan["packages"])
        self.assertEqual(selector.unmapped(selector.ROOT, plan["inputs"]), [])

    def test_units_run_exactly_the_named_packages(self):
        # quest test passes the packages its cache missed, dependents already chosen.
        plan = selector.selection(self.root, None, units=["@example/core"])
        self.assertEqual(list(plan["packages"]), ["@example/core"])
        self.assertFalse(plan["all"])
        everything = [package["name"] for package in self.packages.values()]
        self.assertTrue(selector.selection(self.root, None, units=everything)["all"])
        with self.assertRaisesRegex(ValueError, "unknown workspace packages: @example/missing"):
            selector.selection(self.root, None, units=["@example/missing"])

    def test_cycles_terminate(self):
        self.packages["js/core"]["dependencies"] = {"docs": "workspace:*"}
        self.write()
        self.assertEqual(
            set(self.plan(["js/view/src/index.ts"])["packages"]), {"@example/core", "@example/view", "docs"}
        )

    def calls(self, paths, action="check", github_actions=False, failing=(), units=None):
        # Kept on the test too, for a run that raises.
        calls = self.ran = []
        self.configurations = []

        run = subprocess.run
        popen = subprocess.Popen

        def invoke(args, **kwargs):
            if args[0] == "git":
                return run(args, **kwargs)
            calls.append(list(args))
            if args[:3] == ("bun", "check", "--no-script") and args[-1] != "test/tsconfig.json":
                self.configurations.append(json.loads(Path(args[-1]).read_text()))
            return type("Result", (), {"returncode": 1 if args[0] == "grep" else 0})()

        def script(args, **kwargs):
            if args[:2] == ["bun", "js/common/api.ts"]:
                calls.append(args)
                process = MagicMock(returncode=0)
                process.__enter__.return_value = process
                process.stdin.write.side_effect = lambda line: calls.append(["report", json.loads(line)])
                process.stdin.closed = False
                if ("report", "api") in failing:
                    process.stdin.write.side_effect = BrokenPipeError()
                    process.returncode = 1
                process.wait.return_value = process.returncode
                return process
            if args[:2] != ["bun", "run"]:
                if args[:2] == ["bun", "test"]:
                    calls.append([*args, Path(kwargs["cwd"]).relative_to(self.root).as_posix()])
                    process = MagicMock(stdout=[b"output\n"], returncode=0)
                    process.__enter__.return_value = process
                    process.__exit__.return_value = False
                    return process
                # The real subprocess.run, as for git, starts its process through here.
                return popen(args, **kwargs)
            # A package script, named by its directory.
            directory = Path(kwargs["cwd"]).relative_to(self.root).as_posix()
            calls.append([*args, directory])
            process = MagicMock(stdout=[b"output\n"], returncode=1 if (args[2], directory) in failing else 0)
            process.__enter__.return_value = process
            process.__exit__.return_value = False
            return process

        with (
            patch.dict(selector.os.environ, GITHUB_ACTIONS=str(github_actions).lower()),
            patch.object(selector, "ROOT", self.root),
            patch.object(selector.os, "chdir"),
            patch.object(selector.subprocess, "run", side_effect=invoke),
            patch.object(selector.subprocess, "Popen", side_effect=script),
        ):
            selector.run(action, selector.selection(self.root, paths, units=units))
        return calls

    def test_node_loads_published_tsc_builds_with_their_dependencies_built(self):
        tsc = "rm -rf dist && tsc -b tsconfig.build.json"
        # vite emits the JS here, and `tsc -p` only declarations.
        self.packages["js/core"]["scripts"]["build"] = "rm -rf dist && vite build && tsc -p tsconfig.build.json"
        self.packages["js/view"]["scripts"]["build"] = tsc
        self.packages["js/room"] = {
            "name": "@example/room",
            "dependencies": {"@example/view": "workspace:*", "zod": "^4"},
            "scripts": {"build": tsc},
        }
        self.packages["js/lib"] = {"name": "@example/lib", "scripts": {"build": "tsc -p tsconfig.build.json"}}
        self.packages["js/private"] = {"name": "@example/private", "private": True, "scripts": {"build": tsc}}
        self.write()
        calls = self.calls(["js/room/src/index.ts", "js/lib/src/index.ts", "js/private/src/index.ts"])
        self.assertIn(["bun", "run", "build", "js/core"], calls)
        self.assertIn(["bun", "run", "build", "js/view"], calls)
        loads = calls.index(["node", "sh/js/dist-imports.test.mjs", "js/lib", "js/room"])
        # The dependencies it loads build first.
        self.assertLess(calls.index(["bun", "run", "build", "js/view"]), loads)

    def test_executor_runs_only_selected_package_scripts(self):
        calls = self.calls(["doc/index.md"])
        scripts = sorted(c for c in calls if c[:2] == ["bun", "run"])
        self.assertEqual(scripts, [["bun", "run", "build", "doc"], ["bun", "run", "check", "doc"]])
        self.assertTrue(any(c[:3] == ["bun", "check", "--no-script"] for c in calls))
        self.assertEqual(
            self.configurations,
            [{"extends": "./tsconfig.json", "exclude": ["**/dist", str(self.root / "test/browser")]}],
        )
        self.assertEqual(list((self.root / "test").glob("tmp*.json")), [])

    def test_tests_do_not_build_unselected_packages(self):
        calls = self.calls(["doc/index.md"], "test")
        self.assertEqual(calls[1:], [["bun", "run", "test", "doc"]])

    def test_large_bun_suites_are_sharded_deterministically(self):
        self.packages["doc"]["scripts"]["test"] = "bun test --only-failures"
        directory = self.root / "doc"
        for index in range(16):
            (directory / f"case-{index:02d}.test.ts").write_text('test("case", () => {});\n')
        self.write()
        calls = self.calls(["doc/index.md"], "test")
        shards = [call for call in calls if call[:2] == ["bun", "test"]]
        self.assertEqual(len(shards), selector.shard_count(16))
        self.assertTrue(all(call[2] == "--only-failures" for call in shards))
        self.assertEqual(
            sorted(file for call in shards for file in call[3:-1]),
            [f"./case-{index:02d}.test.ts" for index in range(16)],
        )

    def test_shards_leave_cpus_for_other_packages(self):
        for cpus, files, expected in ((None, 16, 1), (1, 16, 1), (4, 16, 2), (8, 16, 4), (64, 177, 8), (64, 3, 3)):
            with (
                self.subTest(cpus=cpus, files=files),
                patch.object(selector.os, "cpu_count", return_value=cpus),
                patch.object(selector.os, "getloadavg", return_value=(0, 0, 0)),
                patch.dict(selector.os.environ, QUEST_WORKERS="", GITHUB_ACTIONS="", CHECK_DEDICATED_HOST=""),
            ):
                self.assertEqual(selector.shard_count(files), expected)

    def test_worker_budget_has_local_ci_and_override_defaults(self):
        with patch.object(selector.os, "cpu_count", return_value=64), patch.dict(selector.os.environ, {}, clear=True):
            self.assertEqual(selector.worker_budget(), 8)
        with (
            patch.object(selector.os, "cpu_count", return_value=64),
            patch.dict(selector.os.environ, GITHUB_ACTIONS="true", clear=True),
        ):
            self.assertEqual(selector.worker_budget(), 64)
        with (
            patch.object(selector.os, "cpu_count", return_value=64),
            patch.dict(selector.os.environ, QUEST_WORKERS="3", clear=True),
        ):
            self.assertEqual(selector.worker_budget(), 3)

    def test_shards_scale_down_with_host_load(self):
        for load, expected in ((0, 8), (30, 4), (39, 3), (100, 1)):
            with (
                self.subTest(load=load),
                patch.object(selector.os, "cpu_count", return_value=64),
                patch.object(selector.os, "getloadavg", return_value=(load, load, load)),
                patch.dict(selector.os.environ, QUEST_WORKERS="", GITHUB_ACTIONS="", CHECK_DEDICATED_HOST=""),
            ):
                self.assertEqual(selector.shard_count(16), expected)

    @unittest.skipUnless(os.name == "posix", "file-lock test requires POSIX process locks")
    def test_test_slots_bound_concurrent_processes(self):
        context = multiprocessing.get_context("fork")
        started = []
        entered = []
        release = []
        processes = []
        try:

            def start_process():
                start_read, start_write = context.Pipe(False)
                enter_read, enter_write = context.Pipe(False)
                release_read, release_write = context.Pipe(False)
                process = context.Process(
                    target=hold_test_slot,
                    args=(self.root, start_write, enter_write, release_read),
                )
                process.start()
                started.append(start_read)
                entered.append(enter_read)
                release.append(release_write)
                processes.append(process)

            start_process()
            self.assertTrue(started[0].poll(5))
            self.assertTrue(started[0].recv())
            self.assertTrue(entered[0].poll(5))
            self.assertTrue(entered[0].recv())

            start_process()
            self.assertTrue(started[1].poll(5))
            self.assertTrue(started[1].recv())
            self.assertFalse(entered[1].poll(0.2))

            release[0].send(True)
            self.assertTrue(entered[1].poll(5))
            self.assertTrue(entered[1].recv())
            release[1].send(True)
        finally:
            for channel in release:
                try:
                    channel.send(True)
                except (BrokenPipeError, EOFError, OSError):
                    pass
            for process in processes:
                process.join(5)
                if process.is_alive():
                    process.terminate()
                    process.join()
        self.assertTrue(all(process.exitcode == 0 for process in processes))

    @unittest.skipUnless(os.name == "posix", "file-lock test requires POSIX process locks")
    def test_waiting_shards_share_one_descriptor_per_slot(self):
        import fcntl

        capacity = 8
        directory = self.root / ".tmp"
        directory.mkdir(exist_ok=True)
        # Another process's shards, as separate open files conflict even within one process.
        held = [(directory / f"js-test-{index}.lock").open("a+b") for index in range(capacity)]
        inodes = {os.fstat(handle.fileno()).st_ino for handle in held}
        flock = fcntl.flock
        for handle in held:
            flock(handle, fcntl.LOCK_EX)

        def descriptors():
            count = 0
            for name in os.listdir("/dev/fd"):
                try:
                    count += os.fstat(int(name)).st_ino in inodes
                except OSError:
                    pass  # The descriptor that listed the directory.
            return count - sum(not handle.closed for handle in held)

        waiting = threading.Semaphore(0)

        def observed(handle, operation):
            if operation == fcntl.LOCK_EX:
                waiting.release()
            return flock(handle, operation)

        pool = selector.SlotPool()
        try:
            with (
                patch.object(selector, "ROOT", self.root),
                patch.object(selector, "test_capacity", return_value=capacity),
                patch.object(fcntl, "flock", side_effect=observed),
            ):
                requests = [pool.request() for _ in range(50)]
                for _ in range(capacity):
                    self.assertTrue(waiting.acquire(timeout=5))
                self.assertEqual(descriptors(), capacity)
                self.assertFalse(any(request.done() for request in requests))

                # Only a slot in the middle frees, and it alone admits every shard in order.
                held[5].close()
                for index, request in enumerate(requests):
                    released = request.result(timeout=5)
                    self.assertFalse(any(later.done() for later in requests[index + 1 :]))
                    self.assertLessEqual(descriptors(), capacity)
                    released.set()
        finally:
            for handle in held:
                handle.close()

    @unittest.skipUnless(os.name == "posix", "file-lock test requires POSIX process locks")
    def test_unusable_slot_fails_waiting_shards(self):
        (self.root / ".tmp" / "js-test-0.lock").mkdir(parents=True)
        with (
            patch.object(selector, "ROOT", self.root),
            patch.object(selector, "test_capacity", return_value=1),
        ):
            with self.assertRaises(IsADirectoryError):
                selector.SlotPool().request().result(timeout=5)

    def test_owned_package_without_scripts_keeps_harness_check(self):
        self.packages["doc"].pop("scripts")
        self.write()
        calls = self.calls(["doc/index.md"])
        self.assertFalse(any(c[:2] == ["bun", "run"] for c in calls))
        self.assertTrue(any(c[:3] == ["bun", "check", "--no-script"] for c in calls))
        self.assertFalse(any(c[:2] == ["bun", "run"] for c in self.calls(["doc/index.md"], "test")))
        self.assertFalse(any(c[:2] == ["bun", "run"] for c in self.calls(["doc/index.md"], "build")))

    def test_install_built_packages_skip_unlocked_build(self):
        self.packages["js/libav"] = {
            "name": "@moq/libav",
            "scripts": {"check": "bun check --no-script", "build": "bun build.ts"},
        }
        self.packages["js/core"]["dependencies"] = {"@moq/libav": "workspace:*"}
        self.packages["js/core"]["scripts"]["build"] = "tsc -p tsconfig.json"
        self.packages["js/core"]["scripts"]["release"] = "bun ../common/release.ts"
        self.write()
        check_calls = self.calls(["js/libav/build.ts"], "check")
        self.assertEqual(
            sorted(c[-1] for c in check_calls if c[:3] == ["bun", "run", "check"]),
            ["doc", "js/core", "js/libav", "js/view"],
        )
        build_calls = [c for c in check_calls if c[:3] == ["bun", "run", "build"]]
        self.assertTrue(build_calls)
        self.assertFalse(any("js/libav" in c for c in build_calls), build_calls)
        # Runtime closure for unselected deps must also reuse the install-built libav artifact.
        dep_calls = self.calls(["js/core/src/index.ts"], "check")
        self.assertIn(["node", "sh/js/dist-imports.test.mjs", "js/core"], dep_calls)
        dep_builds = [c for c in dep_calls if c[:3] == ["bun", "run", "build"]]
        self.assertTrue(dep_builds)
        self.assertFalse(any("js/libav" in c for c in dep_builds), dep_builds)

    def test_report_stream_includes_install_builds_and_completes_before_return(self):
        for directory in ("js/core", "js/view"):
            self.packages[directory]["scripts"]["release"] = "fixture"
        self.packages["js/libav"] = {"name": "@moq/libav", "scripts": {"release": "fixture", "build": "fixture"}}
        self.write()
        calls = self.calls(None)
        self.assertEqual(calls.count(["bun", "js/common/api.ts", "check", "-"]), 1)
        reports = {c[1]["dir"]: c[1]["built"] for c in calls if c[0] == "report"}
        self.assertCountEqual(reports, ["js/core", "js/view", "js/libav"])
        # A report follows its own build and its workspace dependencies', which it names.
        # Exactly the dependencies a report reads, whatever else finished first.
        self.assertEqual(reports["js/core"], [])
        self.assertEqual(reports["js/view"], ["js/core"])

    def test_dispatch_reuses_dependency_builds_but_runs_each_units_checks(self):
        for directory in ("js/core", "js/view"):
            self.packages[directory]["scripts"]["release"] = "fixture"
        self.write()
        with patch.dict(os.environ, TMPDIR=str(self.root)):
            record = self.root / "moq-js-built"
            record.touch()
            self.calls(None, units=["@example/view"])
            self.assertEqual(record.read_text().splitlines(), ["@example/view"])
            core = self.calls(None, units=["@example/core"])
            self.assertNotIn(["bun", "run", "build", "js/core"], core)
            self.assertIn(["bun", "run", "check", "js/core"], core)
            view = self.calls(None, units=["@example/view"])
            self.assertIn(["report", {"dir": "js/view", "built": ["js/core"]}], view)
            self.assertFalse(any(c[:3] == ["bun", "run", "build"] for c in view))

    def test_dispatch_retries_only_failed_builds(self):
        self.packages["js/view"]["scripts"]["release"] = "fixture"
        self.write()
        with patch.dict(os.environ, TMPDIR=str(self.root)):
            (self.root / "moq-js-built").touch()
            with self.assertRaisesRegex(RuntimeError, "build failed in @example/view"):
                self.calls(None, units=["@example/view"], failing={("build", "js/view")})
            core = self.calls(None, units=["@example/core"])
            self.assertNotIn(["bun", "run", "build", "js/core"], core)
            retry = self.calls(None, units=["@example/view"])
            self.assertIn(["bun", "run", "build", "js/view"], retry)

    def test_clean_checks_ignore_prior_dispatch_builds(self):
        with patch.dict(os.environ, TMPDIR=str(self.root)):
            marker = self.root / "moq-js-built"
            marker.touch()
            self.calls(None, units=["@example/core"])
            build = ["bun", "run", "build", "js/core"]
            self.assertIn(build, self.calls(None, units=["@example/core"], github_actions=True))
            marker.unlink()
            self.assertIn(build, self.calls(None, units=["@example/core"]))

    def test_a_report_names_only_published_builds(self):
        # The report waits for its private dependency's build, but only published ones emit the
        # declarations its cache can key on.
        self.packages["js/view"]["scripts"]["release"] = "fixture"
        self.write()
        calls = self.calls(None)
        reports = {c[1]["dir"]: c[1]["built"] for c in calls if c[0] == "report"}
        self.assertEqual(reports["js/view"], [])

    def test_a_report_builds_its_unselected_published_dependencies(self):
        # Vite builds, so the Node check loads neither: only the report needs core's declarations.
        for directory in ("js/core", "js/view"):
            self.packages[directory]["scripts"].update(build="vite build", release="fixture")
        self.write()
        calls = self.calls(None, units=["@example/view"])
        self.assertIn(["bun", "run", "build", "js/core"], calls)
        reports = {c[1]["dir"]: c[1]["built"] for c in calls if c[0] == "report"}
        self.assertEqual(reports, {"js/view": ["js/core"]})

    def test_a_failed_dependency_build_leaves_its_dependents_unreported(self):
        # Rendering a dependent against its failed dependency's sources would describe what no consumer installs.
        for directory in ("js/core", "js/view", "test/browser"):
            self.packages[directory]["scripts"]["release"] = "fixture"
        self.write()
        with self.assertRaisesRegex(RuntimeError, "build failed in @example/core"):
            self.calls(None, failing={("build", "js/core")})
        reports = [c[1]["dir"] for c in self.ran if c[0] == "report"]
        self.assertEqual(reports, ["test/browser"])

    def test_early_reporter_failure_preserves_build_errors(self):
        self.packages["js/core"]["scripts"]["release"] = "fixture"
        self.write()
        with self.assertRaises(subprocess.CalledProcessError):
            self.calls(None, failing={("report", "api")})
        with self.assertRaisesRegex(RuntimeError, "build failed in docs"):
            self.calls(None, failing={("report", "api"), ("build", "doc")})

    def test_a_failed_script_fails_the_run_after_the_others_finish(self):
        # Both failures are named, so neither stopped the other.
        with self.assertRaisesRegex(RuntimeError, "^js: test failed in browser docs$"):
            self.calls(None, "test", failing={("test", "test/browser"), ("test", "doc")})

    def site_workspace(self):
        self.packages["doc"]["name"] = selector.SITE
        self.packages["doc/api"] = {
            "name": selector.SITE_REFERENCE,
            "devDependencies": {"@example/core": "workspace:*"},
        }
        self.write()
        for path, body in {
            "doc/index.md": "# Docs\n",
            "js/core/src/index.ts": "export const a = 1;\n",
            "js/core/dist/index.d.ts": "export declare const a = 1;\n",
        }.items():
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_text(body)
        subprocess.run(["git", "init", "--quiet", str(self.root)], check=True)
        (self.root / ".gitignore").write_text("dist/\n")

    def test_local_site_build_is_skipped_while_its_inputs_and_declarations_match(self):
        self.site_workspace()

        def builds(paths, github_actions=False, full=False):
            build = ["bun", "run", "build", *selector.local_site(self.root, full), "doc"]
            with patch.dict(os.environ, MOQ_DOC_FULL_BUILD="1" if full else "", clear=False):
                return build in self.calls(paths, github_actions=github_actions)

        self.assertTrue(builds(["js/core/src/index.ts"]))
        # An edit that keeps the declarations reuses the last pass.
        (self.root / "js/core/src/index.ts").write_text("export const a = 1; // internal\n")
        self.assertFalse(builds(["js/core/src/index.ts"]))
        # Full builds use a separate cache entry and always exercise the SPA.
        self.assertTrue(builds(["js/core/src/index.ts"], github_actions=True, full=True))
        for path, body in {
            "js/core/dist/index.d.ts": "export declare const a = 2;\n",
            "doc/index.md": "# Changed\n",
            "doc/api/package.json": json.dumps({**self.packages["doc/api"], "description": "API"}),
        }.items():
            (self.root / path).write_text(body)
            self.assertTrue(builds(["js/core/src/index.ts"]), path)
            self.assertFalse(builds(["js/core/src/index.ts"]), path)
        # Unbuilt, a documented package keys on its sources.
        (self.root / "js/core/src/index.ts").write_text("export const a = 3;\n")
        self.assertTrue(builds(["doc/index.md"]))
        # A failed build stores nothing, so the next check builds again.
        (self.root / "doc/index.md").write_text("# Failing\n")
        with patch.object(selector.subprocess, "run", side_effect=subprocess.CalledProcessError(1, "bun")):
            with self.assertRaises(subprocess.CalledProcessError):
                selector.run("check", self.plan(["doc/index.md"]))
        self.assertTrue(builds(["doc/index.md"]))

    def test_only_an_explicit_all_builds_the_full_site(self):
        self.site_workspace()

        def site(paths, units=None):
            return [
                call[2:-1]
                for call in self.calls(paths, units=units)
                if call[1:3] == ["run", "build"] and call[-1] == "doc"
            ]

        mpa = ["build", *selector.local_site(self.root)]
        # A shared input checks every package, still on the server alone.
        self.assertEqual(site(["bun.lock"]), [mpa])
        self.assertEqual(site(None), [["build"]])

    def test_a_site_whose_inputs_change_during_its_build_is_not_recorded(self):
        self.site_workspace()
        build = ["bun", "run", "build", *selector.local_site(self.root), "doc"]
        # The key before and after each build; a recorded pass computes only the first.
        with patch.object(selector, "site_key", side_effect=["old", "new", "new", "new", "new"]):
            built = [build in self.calls(["doc/index.md"]) for _ in range(3)]
        self.assertEqual(built, [True, True, False])

    def test_a_locked_command_waits_for_the_dist_lock(self):
        with patch.object(selector, "ROOT", self.root), patch.object(sys, "argv", ["workspace.py", "locked", "false"]):
            with patch.object(selector, "dist_lock") as lock, self.assertRaises(SystemExit) as exit:
                selector.main()
        lock.return_value.__enter__.assert_called_once()
        self.assertEqual(exit.exception.code, 1)

    def test_local_site_build_starts_from_empty_output(self):
        self.site_workspace()
        stale = self.root / selector.LOCAL_SITE_OUTPUT / "stale.html"

        def plant():
            stale.parent.mkdir(parents=True, exist_ok=True)
            stale.write_text("stale")

        plant()
        self.calls(["js/core/src/index.ts"])
        self.assertFalse(stale.exists())
        # A skipped build leaves its last output alone.
        plant()
        self.calls(["js/core/src/index.ts"])
        self.assertTrue(stale.exists())
        # Output it cannot empty fails the check before it builds or records a pass.
        (self.root / "doc/index.md").write_text("# Changed\n")
        stamp = self.root / "node_modules/.cache/moq-doc-site-mpa"
        before = stamp.read_text()
        # A file where the output directory goes cannot be emptied as one, even by root.
        output = self.root / selector.LOCAL_SITE_OUTPUT
        shutil.rmtree(output)
        output.write_text("not a directory")
        with self.assertRaises(OSError):
            self.calls(["js/core/src/index.ts"])
        self.assertTrue(output.is_file())
        self.assertNotIn(["bun", "run", "build", *selector.local_site(self.root), "doc"], self.ran)
        self.assertFalse(stamp.exists() and stamp.read_text() != before)

    def test_split_site_check_only_trusts_builds_from_this_dispatch(self):
        self.site_workspace()
        source = self.root / "js/core/src/index.ts"
        declaration = self.root / "js/core/dist/index.d.ts"

        def builds(*units):
            with tempfile.TemporaryDirectory() as scratch, patch.dict(os.environ, TMPDIR=scratch):
                (Path(scratch) / "moq-js-built").touch()
                for unit in units:
                    self.calls(None, units=[unit])
                build = ["bun", "run", "build", *selector.local_site(self.root), "doc"]
                return build in self.calls(None, units=[selector.SITE])

        self.assertTrue(builds("@example/core", "@example/view"))
        source.write_text("export const a = 1; // internal")
        self.assertFalse(builds("@example/core", "@example/view"))
        declaration.write_text("export declare const a = 2;")
        self.assertTrue(builds("@example/core"))
        self.assertTrue(builds("@example/view"))
        source.write_text("export const a = 3;")
        self.assertTrue(builds("@example/view"))
        declaration.unlink()
        source.write_text("export const a = 4;")
        self.assertTrue(builds())

    def test_empty_selection_runs_nothing(self):
        self.assertEqual(self.calls([]), [])

    def test_new_workspace_patterns_fail_loud(self):
        (self.root / "package.json").write_text('{"workspaces":["js/*"]}')
        with self.assertRaisesRegex(ValueError, "unsupported workspace pattern"):
            self.plan(None)

    def test_duplicate_names_fail_loud(self):
        self.packages["doc"]["name"] = "@example/core"
        self.write()
        with self.assertRaisesRegex(ValueError, "duplicate workspace name"):
            self.plan(None)


if __name__ == "__main__":
    unittest.main()
