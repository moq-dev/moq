#!/usr/bin/env python3
"""Check when sh/xtask reuses the binary it built, and when it asks Cargo again."""

import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from test_env import real_tool

ROOT = Path(__file__).resolve().parents[1]
# Builds a binary that prints the source it was built from, then runs $DURING_BUILD as an edit that lands meanwhile.
CARGO = r"""#!/usr/bin/env bash
echo build >>"$CALLS"
while [[ $1 != --target-dir ]]; do shift; done
mkdir -p "$2/debug"
printf '#!/bin/sh\necho "%s $*"\n' "$(cat rs/xtask/src/main.rs)" >"$2/debug/xtask"
chmod +x "$2/debug/xtask"
eval "${DURING_BUILD:-}"
cd "$2/debug" && echo "$PWD/xtask"
"""


def build_inputs(packages):
    """Cargo resolves inherited, renamed and target-specific path dependencies."""
    deps = {Path(pkg["manifest_path"]).parent: pkg["dependencies"] for pkg in packages}
    reached = {ROOT / "rs/xtask"}
    pending = list(reached)
    while pending:
        for dep in deps[pending.pop()]:
            if dep["kind"] != "dev" and dep.get("path"):
                path = Path(dep["path"])
                if path not in reached:
                    reached.add(path)
                    pending.append(path)
    return {path.relative_to(ROOT).as_posix() for path in reached}


class XtaskTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name).resolve()
        self.root = self.temp / "repo"
        for path in (
            "rs/xtask/src/main.rs",
            "rs/xtask/Cargo.toml",
            "rs/libmoq/header.rs",
            "rs/other/src/lib.rs",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".cargo/config.toml",
        ):
            self.write(path, "v1")
        (self.root / "sh").mkdir()
        shutil.copy(ROOT / "sh/xtask", self.root / "sh/xtask")
        self.bin = self.temp / "bin"
        self.bin.mkdir()
        self.tool("cargo", CARGO)
        self.tool("rustc", "#!/bin/sh\necho rustc 1\n")
        self.calls = self.temp / "calls"
        self.env = {
            "PATH": f"{self.bin}:{Path(real_tool('git')).parent}:{os.environ['PATH']}",
            "CALLS": str(self.calls),
            "LOCAL_SUPERVISED": "1",
        }

    def write(self, path, text):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text)

    def tool(self, name, text):
        (self.bin / name).write_text(text)
        (self.bin / name).chmod(0o755)

    def run_xtask(self, *args, **env):
        """What the binary printed, and how many builds the call took."""
        self.calls.write_text("")
        result = subprocess.run(
            ["bash", "sh/xtask", *args], cwd=self.root, env=self.env | env, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip(), len(self.calls.read_text().splitlines())

    def test_unchanged_inputs_build_once(self):
        self.assertEqual(self.run_xtask("jobs", "x"), ("v1 jobs x", 1))
        self.assertEqual(self.run_xtask("jobs", "y"), ("v1 jobs y", 0))
        self.assertEqual(self.run_xtask(), (str(self.root / "target/xtask/debug/xtask"), 0))
        # Another crate's sources build nothing into it.
        self.write("rs/other/src/lib.rs", "v2")
        self.assertEqual(self.run_xtask("z"), ("v1 z", 0))

    def test_a_changed_input_builds_again(self):
        self.run_xtask()
        for path in (
            "rs/xtask/src/main.rs",
            "rs/xtask/src/added.rs",
            "rs/xtask/Cargo.toml",
            "rs/libmoq/header.rs",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            ".cargo/host.toml",
        ):
            with self.subTest(path=path):
                self.write(path, "v2")
                self.assertEqual(self.run_xtask()[1], 1)
                self.assertEqual(self.run_xtask()[1], 0)
        self.assertEqual(self.run_xtask("x"), ("v2 x", 0))
        (self.root / "rs/xtask/src/added.rs").unlink()
        self.assertEqual(self.run_xtask()[1], 1)

    def test_another_toolchain_or_flag_builds_again(self):
        self.run_xtask()
        self.tool("rustc", "#!/bin/sh\necho rustc 2\n")
        self.assertEqual(self.run_xtask()[1], 1)
        for name in ("RUSTFLAGS", "CARGO_BUILD_TARGET", "CARGO_PROFILE_DEV_OPT_LEVEL"):
            with self.subTest(name=name):
                self.assertEqual(self.run_xtask(**{name: "1"})[1], 1)
                self.assertEqual(self.run_xtask(**{name: "1"})[1], 0)
        # Parallelism changes no output.
        self.run_xtask()
        self.assertEqual(self.run_xtask(CARGO_BUILD_JOBS="1")[1], 0)

    def test_a_missing_binary_or_input_asks_cargo(self):
        binary = Path(self.run_xtask()[0])
        binary.unlink()
        self.assertEqual(self.run_xtask()[1], 1)
        self.assertEqual(self.run_xtask()[1], 0)
        # Cargo says what is wrong with a tree missing an input, every time.
        (self.root / "rust-toolchain.toml").unlink()
        self.assertEqual(self.run_xtask()[1], 1)
        self.assertEqual(self.run_xtask()[1], 1)

    def test_a_replaced_binary_asks_cargo(self):
        # As another branch's sh/xtask does, which knows no stamp.
        binary = Path(self.run_xtask()[0])
        binary.write_text("#!/bin/sh\necho old\n")
        self.assertEqual(self.run_xtask("x"), ("v1 x", 1))
        self.assertEqual(self.run_xtask("x"), ("v1 x", 0))

    def test_an_edit_during_the_build_leaves_no_stamp(self):
        edit = "echo v2 >rs/xtask/src/main.rs"
        self.assertEqual(self.run_xtask("x", DURING_BUILD=edit), ("v1 x", 1))
        self.assertEqual(self.run_xtask("x"), ("v2 x", 1))
        # Nor does v2's own stamp outlive the binary that a build of v3 replaced.
        self.write("rs/xtask/src/main.rs", "v3")
        self.assertEqual(self.run_xtask("x", DURING_BUILD=edit), ("v3 x", 1))
        self.assertEqual(self.run_xtask("x"), ("v2 x", 1))

    def test_a_target_directory_outside_the_checkout_is_cargos(self):
        for directory in (str(self.temp / "shared"), "../shared", "D:/shared"):
            with self.subTest(directory=directory):
                self.assertEqual(self.run_xtask(CARGO_TARGET_DIR=directory)[1], 1)
                self.assertEqual(self.run_xtask(CARGO_TARGET_DIR=directory)[1], 1)
        inside = str(self.root / "target/check-doc")
        self.assertEqual(self.run_xtask(CARGO_TARGET_DIR=inside)[1], 1)
        self.assertEqual(self.run_xtask(CARGO_TARGET_DIR=inside)[1], 0)

    def test_transitive_build_inputs(self):
        def package(name, *dependencies):
            return {"manifest_path": str(ROOT / "rs" / name / "Cargo.toml"), "dependencies": dependencies}

        inputs = build_inputs(
            [
                package("xtask", {"kind": None, "path": str(ROOT / "rs/direct")}, {"kind": "dev", "path": "ignored"}),
                package("direct", {"kind": "build", "path": str(ROOT / "rs/transitive")}),
                package("transitive", {"kind": None}),
            ]
        )
        self.assertEqual(inputs, {"rs/xtask", "rs/direct", "rs/transitive"})

    def test_the_inputs_cover_what_the_sources_read(self):
        inputs = re.search(r"^inputs=\((.*)\)$", (ROOT / "sh/xtask").read_text(), re.M)[1].split()
        reads = subprocess.check_output(["bash", "sh/rs/reads.sh"], cwd=ROOT, text=True).splitlines()
        reads = [line.split()[1] for line in reads if line.startswith("rs/xtask ")]
        self.assertIn("rs/libmoq/header.rs", reads)
        metadata = json.loads(
            subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT)
        )
        reads.extend(build_inputs(metadata["packages"]))
        for read in reads:
            with self.subTest(read=read):
                self.assertTrue(any(read == path or read.startswith(f"{path}/") for path in inputs))


if __name__ == "__main__":
    unittest.main()
