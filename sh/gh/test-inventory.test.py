"""The inventory names every opt-in test target no workflow reaches, and only those."""

import importlib.util
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("test_inventory", Path(__file__).with_name("test-inventory.py"))
module = importlib.util.module_from_spec(spec)
# Dataclasses resolve string annotations through the module's entry here.
sys.modules[spec.name] = module
spec.loader.exec_module(module)

# One crate with ignored tests at every module depth, two benches, and a fuzz crate.
CRATE = {
    "rs/media/Cargo.toml": """
        [package]
        name = "media"

        [[bench]]
        name = "decode"
        harness = false
    """,
    "rs/media/src/lib.rs": """
        mod gpu;

        #[cfg(test)]
        #[path = "probe_test.rs"]
        #[expect(
        \tclippy::unwrap_used,
        \treason = "tests"
        )]
        mod probe;
    """,
    "rs/media/src/gpu.rs": """
        #[cfg(test)]
        mod tests {
        \t#[test]
        \t#[ignore = "needs a GPU"]
        \tfn renders() {}

        \t#[test]
        \t#[ignore = "needs a GPU"]
        \t#[expect(
        \t\tclippy::unwrap_used,
        \t\treason = "a multi-line attribute between the ignore and the fn"
        \t)]
        \tfn exports() {}
        }
    """,
    "rs/media/src/probe_test.rs": """
        #[test]
        #[ignore = "slow"]
        fn long_sweep() {}
    """,
    "rs/media/tests/device.rs": """
        #[test]
        #[ignore = "needs a speaker"]
        fn plays() {}
    """,
    "rs/media/benches/decode.rs": "",
    "rs/media/benches/encode.rs": "",
    "rs/media/fuzz/Cargo.toml": """
        [package]
        name = "media-fuzz"

        [package.metadata]
        cargo-fuzz = true

        [[bin]]
        name = "frame"
        path = "fuzz_targets/frame.rs"

        [[bin]]
        name = "header"
        path = "fuzz_targets/header.rs"
    """,
    "rs/media/fuzz/fuzz_targets/frame.rs": "",
    "rs/media/fuzz/fuzz_targets/header.rs": "",
    "quest/m2/gpu.md": "# [S] GPU\n",
    "sh/fuzz.sh": 'cargo +nightly fuzz run "$1"\n',
    "sh/a.test.py": "",
    "sh/b.test.py": "",
}

JUSTFILE = """
    mod rs

    gate:
        python3 sh/a.test.py
        just rs test -p media --lib --run-ignored only -E 'test(/^gpu::tests::(renders|exports)$/)'
        cargo bench -p media --bench decode
        # Neither a comment nor a build runs anything: python3 sh/b.test.py
        cargo bench --no-run -p media --bench encode
        cargo +nightly build -p media --bench encode # bash sh/b.test.py
"""

RS = """
    set working-directory := '..'

    [positional-arguments]
    test *args:
        cargo nextest run --tests "$@"

    fuzz target:
        sh/fuzz.sh {{ target }}

    # A selection of its own, so an unreached copy is an orphan too.
    sweep:
        just rs test -p media --lib --run-ignored only -E 'test(long_sweep)'
"""

WORKFLOW = """
    on: push
    jobs:
      gate:
        runs-on: ubuntu-latest
        steps:
          - run: just gate
      fuzz:
        runs-on: ubuntu-latest
        strategy:
          matrix:
            target: [frame]
        steps:
          - run: just rs fuzz ${{ matrix.target }}
"""


class InventoryTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        files = {**CRATE, "justfile": JUSTFILE, "rs/justfile": RS, ".github/workflows/ci.yml": WORKFLOW}
        for name, text in files.items():
            self.write(name, text)
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)

    def write(self, name: str, text: str):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(textwrap.dedent(text).lstrip("\n"))

    def orphans(self) -> dict[str, str]:
        orphans, errors = module.inventory(self.root)
        self.assertEqual(errors, [])
        return dict(orphans)

    def run_main(self) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["python3", str(Path(module.__file__)), "--root", str(self.root)], capture_output=True, text=True
        )

    def test_reports_each_orphan_with_where_it_was_found(self):
        self.assertEqual(
            self.orphans(),
            {
                "ignore media::probe::long_sweep": "rs/media/src/probe_test.rs:2",
                "ignore media::plays": "rs/media/tests/device.rs:2",
                "bench media::encode": "rs/media/Cargo.toml",
                "fuzz media-fuzz::header": "rs/media/fuzz/Cargo.toml",
                "recipe rs::sweep": "rs/justfile:11",
                "script sh/b.test.py": "sh/b.test.py",
            },
        )

    def test_a_reached_recipe_covers_its_selection(self):
        self.write(
            ".github/workflows/nightly.yml",
            """
            on: schedule
            jobs:
              sweep:
                runs-on: ubuntu-latest
                defaults:
                  run:
                    working-directory: rs
                steps:
                  - run: just sweep
        """,
        )
        orphans = self.orphans()
        self.assertNotIn("recipe rs::sweep", orphans)
        self.assertNotIn("ignore media::probe::long_sweep", orphans)

    def test_an_action_script_input_is_a_caller(self):
        # android-emulator-runner runs its `script:` input as shell, once the emulator is up.
        self.write(
            ".github/workflows/emulator.yml",
            """
            on: workflow_call
            jobs:
              emulator:
                runs-on: ubuntu-latest
                steps:
                  - uses: reactivecircus/android-emulator-runner@v2
                    with:
                      api-level: 34
                      script: just rs sweep
        """,
        )
        orphans = self.orphans()
        self.assertNotIn("recipe rs::sweep", orphans)
        self.assertNotIn("ignore media::probe::long_sweep", orphans)

    def test_a_renamed_binary_is_selected_by_its_own_name(self):
        # A `[[bin]]` naming src/main.rs replaces the package-named binary Cargo would infer.
        self.write("rs/tool/Cargo.toml", '[package]\nname = "tool"\n\n[[bin]]\nname = "t"\npath = "src/main.rs"\n')
        self.write("rs/tool/src/main.rs", '#[test]\n#[ignore = "slow"]\nfn sweep() {}\n')
        self.assertIn("ignore tool::sweep", self.orphans())
        self.write("justfile", JUSTFILE + "        cargo nextest run -p tool --bin t --run-ignored only\n")
        self.assertNotIn("ignore tool::sweep", self.orphans())

    def test_a_verify_package_does_not_reinventory_the_sources_it_rebuilds(self):
        # Like rs/kio/verify/: its own lib target points at another package's sources.
        self.write(
            "rs/media/verify/Cargo.toml",
            '[workspace]\n\n[package]\nname = "media-verify"\n\n[lib]\nname = "media"\npath = "../src/lib.rs"\n',
        )
        orphans = self.orphans()
        self.assertIn("ignore media::probe::long_sweep", orphans)
        self.assertFalse([name for name in orphans if name.startswith("ignore media-verify::")], orphans)

    def test_cargo_ndk_options_are_not_test_filters(self):
        caller = "just rs test -p media --lib --run-ignored only -E 'test(/^gpu::tests::(renders|exports)$/)'"
        ndk = 'cargo ndk -t "$abi" --platform 26 test -p media --lib -- --ignored gpu::tests::renders'
        self.write("justfile", JUSTFILE.replace(caller, ndk))
        orphans = self.orphans()
        self.assertNotIn("ignore media::gpu::tests::renders", orphans)
        # Neither `26` nor the wrapped `test` subcommand is a filter that selects it.
        self.assertIn("ignore media::gpu::tests::exports", orphans)

    def test_a_build_only_cargo_command_runs_no_ignored_test(self):
        caller = "just rs test -p media --lib --run-ignored only -E 'test(/^gpu::tests::(renders|exports)$/)'"
        ndk = "cargo ndk -t x86_64 --platform 26 test -p media --lib --no-run -- --ignored gpu::tests::renders"
        self.write("justfile", JUSTFILE.replace(caller, ndk))
        self.assertIn("ignore media::gpu::tests::renders", self.orphans())

    def test_no_run_passes_through_recipes_and_scripts(self):
        # As android.yml builds through the same recipe it later runs the tests with.
        caller = "just rs test -p media --lib --run-ignored only -E 'test(/^gpu::tests::(renders|exports)$/)'"
        self.write("justfile", JUSTFILE.replace(caller, ""))
        self.write("sh/ndk.sh", 'cargo ndk -t x86_64 test -p media --lib "$@" -- --ignored gpu::tests::renders\n')
        self.write(
            "rs/justfile",
            RS
            + """
    [positional-arguments]
    ndk *args:
        bash sh/ndk.sh "$@"
""",
        )
        steps = """
            on: schedule
            jobs:
              ndk:
                runs-on: ubuntu-latest
                steps:
                  - run: just rs ndk --no-run
        """
        self.write(".github/workflows/ndk.yml", steps)
        self.assertIn("ignore media::gpu::tests::renders", self.orphans())

        self.write(".github/workflows/ndk.yml", steps + "          - run: just rs ndk\n")
        self.assertNotIn("ignore media::gpu::tests::renders", self.orphans())

    def test_workers_are_tested_by_their_lockfile(self):
        self.write("infra/worker/bun.lock", "")
        self.write("infra/worker/src/policy.test.ts", "")
        self.write("infra/worker/justfile", "test:\n    bun test\n")
        orphans = self.orphans()
        self.assertIn("recipe infra/worker::test", orphans)
        self.assertIn("script infra/worker/src/policy.test.ts", orphans)

        self.write("sh/js/workers.sh", "")
        self.write("justfile", JUSTFILE + "        bash sh/js/workers.sh\n")
        orphans = self.orphans()
        self.assertNotIn("recipe infra/worker::test", orphans)
        self.assertNotIn("script infra/worker/src/policy.test.ts", orphans)

    def test_a_commented_out_caller_covers_nothing(self):
        caller = "just rs test -p media --lib --run-ignored only -E 'test(/^gpu::tests::(renders|exports)$/)'"
        self.write("justfile", JUSTFILE.replace(caller, f"echo disabled # {caller}"))
        orphans = self.orphans()
        self.assertIn("ignore media::gpu::tests::renders", orphans)
        self.assertIn("ignore media::gpu::tests::exports", orphans)

        # A `#` inside a word or quotes is not a comment.
        self.write("justfile", JUSTFILE.replace(caller, f"echo 'a # b' a#b && {caller}"))
        self.assertNotIn("ignore media::gpu::tests::renders", self.orphans())

    def test_the_module_dispatcher_reaches_each_registered_module(self):
        # sh/dispatch.sh runs `just <module> check` for each `module` registration.
        self.write("sh/dispatch.sh", "module() { :; }\nmodule rs '^rs/' \\\n    tools='cargo' fix\n")
        self.write("rs/justfile", RS + "\n    check:\n        just rs sweep\n")
        self.assertIn("recipe rs::sweep", self.orphans())

        self.write("justfile", JUSTFILE + "        bash sh/dispatch.sh check\n")
        orphans = self.orphans()
        self.assertNotIn("recipe rs::sweep", orphans)
        self.assertNotIn("ignore media::probe::long_sweep", orphans)

    def test_a_dispatcher_runs_only_the_branch_its_caller_selects(self):
        self.write(
            "sh/group.sh",
            """
            #!/usr/bin/env bash
            case "${1:-}" in
                # The sweep needs its own branch.
                sweep)
                    just rs sweep
                    ;;
                quick) echo quick ;;
                *) exit 2 ;;
            esac
        """,
        )
        # A test that runs the script under stubs selects no branch.
        self.write("sh/group.test.py", 'SCRIPT = "sh/group.sh"\n')
        self.write(
            "justfile",
            JUSTFILE.replace("gate:", "gate: groups")
            + """
    group name:
        sh/group.sh {{ quote(name) }}

    groups:
        python3 sh/group.test.py
        just group quick
""",
        )
        orphans = self.orphans()
        self.assertIn("recipe rs::sweep", orphans)
        self.assertIn("ignore media::probe::long_sweep", orphans)

        self.write("justfile", (self.root / "justfile").read_text().replace("just group quick", "just group sweep"))
        orphans = self.orphans()
        self.assertNotIn("recipe rs::sweep", orphans)
        self.assertNotIn("ignore media::probe::long_sweep", orphans)

    def test_a_fuzz_caller_runs_only_the_branch_it_selects(self):
        self.write(
            "sh/pick.sh",
            """
            case "$1" in
                fuzz) cargo +nightly fuzz run "$2" ;;
                show) echo "$2" ;;
            esac
        """,
        )
        self.write("rs/justfile", RS + "\n    pick mode target:\n        sh/pick.sh {{ mode }} {{ target }}\n")
        self.write("justfile", JUSTFILE + "        just rs pick show header\n")
        self.assertIn("fuzz media-fuzz::header", self.orphans())

        self.write("justfile", JUSTFILE + "        just rs pick fuzz header\n")
        self.assertNotIn("fuzz media-fuzz::header", self.orphans())

    def test_a_recipe_running_an_unreached_branch_runs_tests(self):
        self.write(
            "sh/group.sh",
            """
            case "$1" in
                sweep) cargo nextest run -p media ;;
                quick) echo quick ;;
            esac
        """,
        )
        self.write(
            "rs/justfile", RS + "\n    slow:\n        sh/group.sh sweep\n\n    fast:\n        sh/group.sh quick\n"
        )
        self.write("justfile", JUSTFILE + "        just rs fast\n")
        orphans = self.orphans()
        self.assertIn("recipe rs::slow", orphans)
        self.assertNotIn("recipe rs::fast", orphans)

        self.write("justfile", JUSTFILE + "        sh/group.sh sweep\n")
        self.assertNotIn("recipe rs::slow", self.orphans())

    def test_a_python_orchestrator_runs_only_the_subcommand_it_selects(self):
        self.write(
            "sh/orchestrate.py",
            """
            import argparse
            import subprocess


            def lint():
                print("lint")


            def check():
                subprocess.run(["python3", "sh/b.test.py"], check=True)


            def main():
                parser = argparse.ArgumentParser()
                parser.add_subparsers(dest="command", required=True)
                args = parser.parse_args()
                if args.command == "lint":
                    lint()
                elif args.command == "check":
                    check()


            main()
        """,
        )
        self.write("justfile", JUSTFILE + "        python3 sh/orchestrate.py lint\n")
        self.assertIn("script sh/b.test.py", self.orphans())

        self.write("justfile", JUSTFILE + "        python3 sh/orchestrate.py check\n")
        self.assertNotIn("script sh/b.test.py", self.orphans())

        # An option ahead of the subcommand leaves it unknown.
        self.write("justfile", JUSTFILE + "        python3 sh/orchestrate.py --verbose lint\n")
        self.assertNotIn("script sh/b.test.py", self.orphans())

        self.write(
            "sh/orchestrate.py",
            """
            import subprocess
            import sys

            match sys.argv[1]:
                case "lint" | "fmt":
                    print("lint")
                case _:
                    subprocess.run(["python3", "sh/b.test.py"], check=True)
        """,
        )
        self.write("justfile", JUSTFILE + "        python3 sh/orchestrate.py fmt\n")
        self.assertIn("script sh/b.test.py", self.orphans())

        self.write("justfile", JUSTFILE + "        python3 sh/orchestrate.py check\n")
        self.assertNotIn("script sh/b.test.py", self.orphans())

        # Code after separate tests on the subcommand runs for any other one, so every part counts.
        self.write(
            "sh/orchestrate.py",
            """
            import subprocess
            import sys

            if sys.argv[1] == "lint":
                sys.exit(0)
            if sys.argv[1] == "fmt":
                sys.exit(0)
            subprocess.run(["python3", "sh/b.test.py"], check=True)
        """,
        )
        self.write("justfile", JUSTFILE + "        python3 sh/orchestrate.py lint\n")
        self.assertNotIn("script sh/b.test.py", self.orphans())

        # A `main(argv)` parameter is not sys.argv, so its `argv[1]` is no dispatch.
        self.write(
            "sh/orchestrate.py",
            """
            import subprocess
            import sys


            def main(argv):
                if argv[1] == "check":
                    subprocess.run(["python3", "sh/b.test.py"], check=True)


            main(sys.argv[1:])
        """,
        )
        self.assertNotIn("script sh/b.test.py", self.orphans())

    def test_a_module_two_targets_compile_reports_its_ignored_test_once(self):
        self.write("rs/tool/Cargo.toml", '[package]\nname = "tool"\n')
        self.write("rs/tool/src/lib.rs", "mod shared;\n")
        self.write("rs/tool/src/main.rs", "mod shared;\nfn main() {}\n")
        self.write("rs/tool/src/shared.rs", '#[test]\n#[ignore = "slow"]\nfn sweep() {}\n')
        orphans, _ = module.inventory(self.root)
        self.assertEqual(
            [where for key, where in orphans if key == "ignore tool::shared::sweep"], ["rs/tool/src/shared.rs:2"]
        )

    def test_a_bun_workspace_covers_its_tests_once_its_runner_is_reached(self):
        self.write("package.json", '{"workspaces": ["js/net"]}')
        for package in ("js/net", "js/loose"):
            self.write(f"{package}/package.json", '{"scripts": {"test": "bun test src"}}')
            self.write(f"{package}/src/codec.test.ts", "")
        orphans = self.orphans()
        self.assertIn("script js/net/src/codec.test.ts", orphans)
        self.assertIn("script js/loose/src/codec.test.ts", orphans)

        self.write("sh/js/workspace.py", "")
        # A reached script that only names the runner, or a script that runs it, as the checker
        # does, runs neither.
        self.write("sh/run.sh", "python3 sh/js/workspace.py test --all\n")
        self.write("sh/check.py", 'RUNNERS = ["sh/js/workspace.py", "sh/run.sh"]\n')
        self.write("justfile", JUSTFILE + "        python3 sh/check.py\n")
        self.assertIn("script js/net/src/codec.test.ts", self.orphans())

        self.write("justfile", JUSTFILE + "        python3 sh/js/workspace.py test --all\n")
        orphans = self.orphans()
        self.assertNotIn("script js/net/src/codec.test.ts", orphans)
        self.assertIn("script js/loose/src/codec.test.ts", orphans)

        # The runner runs only the `check`, `test`, and `build` scripts.
        self.write("js/net/package.json", '{"scripts": {"manual-test": "bun test src"}}')
        self.assertIn("script js/net/src/codec.test.ts", self.orphans())

    def test_bun_file_paths_are_exact_in_every_scripted_caller(self):
        self.write(
            "justfile",
            JUSTFILE
            + """
    files := '''
        test/compat.test.ts
        test/view.test.tsx
        ./test/exact.test.ts
    '''

    local:
        cd test && bash ../sh/local.sh bun test {{ replace(files, "\\n", " ") }}
""",
        )
        self.write("sh/local.sh", '"$@"\n')
        self.write(
            "sh/run.sh",
            'bun test \\\n    "test/codec.test.ts" test/a.test.jsx test/b.test.cjs '
            "./test/exact.test.ts # bun test commented.test.ts\n",
        )
        self.write("package.json", '{"scripts": {"test": "bun test test/codec.spec.ts test/codec.test.cts"}}')
        workflow = self.root / ".github/workflows/ci.yml"
        self.write(str(workflow.relative_to(self.root)), WORKFLOW + "          - run: bun test test/frame.test.ts\n")
        _, errors = module.inventory(self.root)
        self.assertEqual(
            errors,
            [
                ".github/workflows/ci.yml (fuzz): bun test test/frame.test.ts is a substring filter;"
                " prefix the file path with ./",
                "justfile:17: bun test test/compat.test.ts is a substring filter; prefix the file path with ./",
                "justfile:17: bun test test/view.test.tsx is a substring filter; prefix the file path with ./",
                "package.json scripts.test: bun test test/codec.spec.ts is a substring filter;"
                " prefix the file path with ./",
                "package.json scripts.test: bun test test/codec.test.cts is a substring filter;"
                " prefix the file path with ./",
                "sh/run.sh: bun test test/a.test.jsx is a substring filter; prefix the file path with ./",
                "sh/run.sh: bun test test/b.test.cjs is a substring filter; prefix the file path with ./",
                "sh/run.sh: bun test test/codec.test.ts is a substring filter; prefix the file path with ./",
            ],
        )
        self.write(
            "sh/run.sh",
            'bun test ./test/codec.test.ts /source/test/exact.test.ts src -t "codec.test.ts" --preload setup.ts\n'
            "# bun test commented.test.ts\n",
        )
        self.assertFalse(any("sh/run.sh:" in error for error in module.inventory(self.root)[1]))

    def test_bun_guard_reads_the_working_tree_after_unstaged_deletions(self):
        files = {"sh/run.sh": "bun test ./codec.test.ts\n", "web/package.json": '{"scripts": {"test": "bun test"}}'}
        for name, text in files.items():
            self.write(name, text)
        subprocess.run(["git", "add", *files], cwd=self.root, check=True)
        for name, text in files.items():
            with self.subTest(name=name):
                (self.root / name).unlink()
                try:
                    self.orphans()
                finally:
                    self.write(name, text)

    def test_a_js_bench_entry_point_needs_a_caller(self):
        # Nightly's shape: a loop's literal names reach a recipe parameter through a helper's "$@".
        self.write(
            "sh/nightly.sh",
            """
            #!/usr/bin/env bash
            javascript() {
                local label=$1
                shift
                "$@" | tee "$label.csv"
            }
            for benchmark in fills; do
                javascript "$benchmark" just js bench "$benchmark"
            done
            javascript page just js page-bench
        """,
        )
        self.write(
            "js/justfile",
            """
            bench name:
                bun net/bench/{{ name }}.ts

            page-bench:
                bun watch/bench/page.ts

            gc-bench:
                bun net/bench/gc.ts
        """,
        )
        self.write("justfile", JUSTFILE.replace("    mod rs\n", "    mod js\n    mod rs\n") + "        sh/nightly.sh\n")
        # A module, imported with or without its extension, and a page a bench bundles are not
        # entry points; a doc comment naming its loader, a commented-out import, or a test
        # importing it changes nothing.
        self.write(
            "js/net/bench/fills.ts",
            'import { sweep } from "./sweep";\nimport "./shared.ts"; // import "./forward";\n// import "./gc";\n',
        )
        self.write("js/net/bench/sweep.ts", "/** Shared by `fills.ts` and `forward.ts`. */\n")
        self.write("js/net/bench/shared.ts", "")
        self.write("js/net/bench/forward.ts", 'import { sweep } from "./sweep.ts";\n')
        self.write("js/net/bench/forward.test.ts", 'await import("./forward");\n')
        self.write("js/net/bench/gc.ts", "")
        self.write(
            "js/watch/bench/page.ts",
            'import { chromium } from "playwright";\n'
            "await Bun.build({ entrypoints: [`${import.meta.dir}/page-entry.ts`] });\n",
        )
        self.write("js/watch/bench/page-entry.ts", "")
        orphans = self.orphans()
        self.assertIn("script js/net/bench/forward.ts", orphans)
        self.assertIn("script js/net/bench/gc.ts", orphans)
        self.assertIn("recipe js::gc-bench", orphans)
        for reached in ("fills", "sweep", "shared"):
            self.assertNotIn(f"script js/net/bench/{reached}.ts", orphans)
        self.assertNotIn("script js/watch/bench/page.ts", orphans)
        self.assertNotIn("script js/watch/bench/page-entry.ts", orphans)

        # Dropping a name from the loop, or the browser bench's call, orphans its script.
        nightly = (self.root / "sh/nightly.sh").read_text()
        self.write(
            "sh/nightly.sh",
            nightly.replace("in fills;", "in forward;").replace("javascript page just js page-bench\n", ""),
        )
        orphans = self.orphans()
        self.assertIn("script js/net/bench/fills.ts", orphans)
        self.assertNotIn("script js/net/bench/forward.ts", orphans)
        self.assertIn("script js/watch/bench/page.ts", orphans)
        self.assertIn("recipe js::page-bench", orphans)
        self.assertNotIn("script js/watch/bench/page-entry.ts", orphans)

    def test_a_selection_outside_the_ignored_set_covers_nothing(self):
        # Same filter, but without --run-ignored nextest skips the ignored tests.
        self.write("justfile", JUSTFILE.replace("--run-ignored only ", ""))
        orphans = self.orphans()
        self.assertIn("ignore media::gpu::tests::renders", orphans)
        self.assertIn("ignore media::gpu::tests::exports", orphans)

    def test_allowlist(self):
        orphans = self.orphans()
        allow = [f"{key} /quest/m2/gpu.md" for key in orphans]
        self.write("sh/gh/test-inventory.allow", "\n".join(allow))
        self.assertEqual(self.run_main().returncode, 0)

        # An entry with a caller is stale.
        self.write("sh/gh/test-inventory.allow", "\n".join([*allow, "bench media::decode /quest/m2/gpu.md"]))
        result = self.run_main()
        self.assertEqual(result.returncode, 1)
        self.assertIn("bench media::decode is not an orphan", result.stderr)

        # An entry must name a quest in the tree.
        self.write("sh/gh/test-inventory.allow", "\n".join([*allow[1:], allow[0].replace("gpu.md", "gone.md")]))
        result = self.run_main()
        self.assertEqual(result.returncode, 1)
        self.assertIn("/quest/m2/gone.md is not a quest", result.stderr)

        self.write("sh/gh/test-inventory.allow", "\n".join(allow[1:]))
        result = self.run_main()
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{allow[0].split(' /')[0]} has no CI caller", result.stderr)


class FiltersetTest(unittest.TestCase):
    def test(self):
        test = module.Ignored(module.Target("media", "lib", "media"), "render::export::nv12::tests::round_trip", "")
        for text, expected in (
            ("test(/^render::export::(nv12::)?tests::/)", True),
            ("test(=render::export::nv12::tests::round_trip)", True),
            ("test(round_trip) & not test(/benchmark_/)", True),
            ("test(benchmark_) | package(other)", False),
            ("package(media) - test(nv12)", False),
            ("kind(lib) and binary(media)", True),
            ("(test(a) | test(trip)) & binary_id(media)", True),
        ):
            self.assertEqual(module.Filterset(text).evaluate(test), expected, text)

    def test_unbalanced(self):
        test = module.Ignored(module.Target("media", "lib", "media"), "x", "")
        with self.assertRaises(ValueError):
            module.Filterset("(test(x)").evaluate(test)


if __name__ == "__main__":
    unittest.main()
