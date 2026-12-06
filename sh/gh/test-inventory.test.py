"""The inventory names every opt-in target that breaks its naming convention, and only those."""

import importlib.util
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("test_inventory", Path(__file__).with_name("test-inventory.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

FILES = {
    "justfile": """
        mod rs

        gate:
            python3 sh/a.test.py
            just rs sweep
    """,
    "rs/justfile": """
        sweep:
            cargo nextest run --run-ignored only -E 'test(long_sweep)'

        nested:
            cargo nextest run --run-ignored only

        # Called only from a recipe CI calls.
        outer: nested

        local:
            cargo nextest run --run-ignored only
    """,
    ".github/workflows/ci.yml": """
        on: push
        jobs:
          gate:
            runs-on: ubuntu-latest
            steps:
              # A comment names nothing: just rs local
              - run: just gate
              - run: just rs local --no-run
          tests:
            runs-on: ubuntu-latest
            strategy:
              matrix:
                recipe: ["gh nightly rust", "gh nightly js", "rs outer"]
            steps:
              - run: just ${{ matrix.recipe }}
          fuzz:
            runs-on: ubuntu-latest
            strategy:
              matrix:
                target: [frame]
            steps:
              - run: just rs fuzz ${{ matrix.target }}
    """,
    "sh/gh/nightly.sh": """
        case "$1" in
            rust)
                just rs test -p media --run-ignored only \\
                    -E 'test(benchmark_decode) | test(=codec::benchmark_wire)'
                # A comment names nothing: criterion -p media --bench encode
                criterion -p wild --bench decode
                criterion -p media --bench decode
                criterion -p wild --bench '*'
                swole rooted --manifest-path "$root/rs/rooted/Cargo.toml" --benches
                ;;
            js)
                for benchmark in fills runner; do just js bench "$benchmark"; done
                ;;
        esac
    """,
    "rs/media/Cargo.toml": """
        [package]
        name = "media"
    """,
    "rs/media/src/lib.rs": """
        #[test]
        #[ignore = "slow; run by just rs sweep"]
        fn long_sweep() {}

        #[test]
        #[ignore = "a recipe's dependency; run by just rs nested"]
        #[expect(clippy::unwrap_used, reason = "an attribute between the ignore and the fn")]
        fn nested() {}

        #[test]
        #[ignore = "a benchmark"]
        fn benchmark_decode_frames() {}

        #[test]
        #[ignore = "a benchmark"]
        fn benchmark_encode() {}

        #[test]
        #[ignore = "needs a GPU; run by just rs local"]
        fn renders() {}

        #[test]
        #[ignore]
        fn plays() {}

        // A comment naming `#[ignore]` marks nothing.
        mod benchmark_wire {
            macro_rules! axes {
                ($($axis:ident),+) => {$(
                    #[test]
                    #[ignore = "a table"]
                    fn $axis() {}
                )+};
            }
            axes!(small, large);
        }
    """,
    "rs/media/benches/decode.rs": "",
    "rs/media/benches/encode.rs": "",
    "rs/other/Cargo.toml": """
        [package]
        name = "other"
        autobenches = false

        [[bench]]
        name = "table"
    """,
    "rs/other/benches/unlisted.rs": "",
    "rs/wild/Cargo.toml": """
        [package]
        name = "wild"
    """,
    "rs/wild/benches/any.rs": "",
    "rs/rooted/Cargo.toml": """
        [package]
        name = "rooted"
    """,
    "rs/rooted/benches/all.rs": "",
    "rs/wild/benches/encode.rs": "",
    "rs/media/fuzz/fuzz_targets/frame.rs": "",
    "rs/media/fuzz/fuzz_targets/header.rs": "",
    "js/net/bench/fills.ts": "",
    "js/net/bench/loaded.ts": "",
    "js/net/bench/runner.ts": 'new Worker(new URL("./loaded.ts", import.meta.url));\n',
    "js/net/bench/stray.ts": "",
    "quest/m2/gpu.md": "# [S] GPU\n",
    "sh/a.test.py": "",
    "sh/b.test.py": "",
    "sh/gh/a.test.py": "",
    "js/pkg/package.json": '{"scripts": {"test": "bun test"}}',
    "js/pkg/src/found.test.ts": "",
    "test/peers/explicit.test.ts": "",
    # sh/js/workers.sh runs `bun test` only for a Worker with a `src/*.test.ts`.
    "infra/flat/bun.lock": "",
    "infra/flat/src/a.test.ts": "",
    "infra/flat/src/unit/b.test.ts": "",
    "infra/nested/bun.lock": "",
    "infra/nested/src/unit/c.test.ts": "",
    "sh/gh/test-inventory.allow": "ignore rs/media/src/lib.rs::renders /quest/m2/gpu.md\n",
}


class InventoryTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        for name, text in FILES.items():
            self.write(name, text)
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)

    def write(self, name: str, text: str):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(textwrap.dedent(text).lstrip("\n"))

    def run_main(self) -> subprocess.CompletedProcess:
        script = Path(module.__file__)
        return subprocess.run(["python3", str(script), "--root", str(self.root)], capture_output=True, text=True)

    def test_reports_each_target_outside_the_convention(self):
        orphans, errors = module.inventory(self.root)
        self.assertEqual(errors, [])
        self.assertEqual(
            set(orphans),
            {
                "ignore rs/media/src/lib.rs::benchmark_encode",
                "ignore rs/media/src/lib.rs::renders",
                "ignore rs/media/src/lib.rs::plays",
                "bench media::encode",
                "bench other::table",
                "script sh/gh/a.test.py",
                "script test/peers/explicit.test.ts",
                "script infra/nested/src/unit/c.test.ts",
                "fuzz header",
                "script js/net/bench/stray.ts",
                "script sh/b.test.py",
            },
        )

    def test_allowlist_covers_only_orphans(self):
        result = self.run_main()
        self.assertEqual(result.returncode, 1)
        self.assertNotIn("renders", result.stderr)
        self.assertIn("rs/media/src/lib.rs::plays has no CI caller (rs/media/src/lib.rs:23)", result.stderr)
        self.write("sh/gh/test-inventory.allow", "ignore rs/media/src/lib.rs::long_sweep /quest/m2/missing.md\n")
        result = self.run_main()
        self.assertIn("/quest/m2/missing.md is not a quest in this tree", result.stderr)
        self.assertIn("ignore rs/media/src/lib.rs::long_sweep has a CI caller; drop the entry", result.stderr)

    def test_bun_file_paths_are_exact(self):
        self.write("js/package.json", '{"scripts": {"test": "bun test src/a.test.ts ./src/b.test.ts"}}')
        self.write("sh/run.sh", "bun test --timeout 5 c.browser.ts /abs/d.test.ts\n")
        _, errors = module.inventory(self.root)
        self.assertEqual(
            errors,
            [
                "js/package.json: bun test src/a.test.ts is a substring filter; prefix the file path with ./",
                "sh/run.sh: bun test c.browser.ts is a substring filter; prefix the file path with ./",
            ],
        )


if __name__ == "__main__":
    unittest.main()
