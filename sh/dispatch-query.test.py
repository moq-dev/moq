#!/usr/bin/env python3
"""Exercise pre-setup selection with real diffs and no development toolchain."""

import contextlib
import json
import os
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

import parallel_tests
from test_env import dispatch_env

ROOT = Path(__file__).resolve().parent.parent
# A stub's body that appends its name and arguments to $LISTED, reading out a
# `--files=LIST` (NUL-separated) or an absolute path (a changed-path list), so a
# test sees the files each lint was given after dispatch deletes the lists.
LISTS = r"""
[ -n "${LISTED:-}" ] || exit 0
words=()
for arg; do
    case "$arg" in
        --files=*) while IFS= read -r -d '' file; do words+=("$file"); done <"${arg#--files=}" ;;
        /*) while IFS= read -r file; do words+=("$file"); done <"$arg" ;;
        *) words+=("$arg") ;;
    esac
done
printf '%s %s\n' "${0##*/}" "${words[*]}" >>"$LISTED"
"""

# The pinned quest: records its arguments, and for `quest test` runs each task
# --only names with the `run` script quest.toml gives it, as quest would on a
# cache miss, so a test sees the recipes behind each task. QUEST_FAIL names
# tasks that fail with status 3 instead.
QUEST = """#!{python}
import os, subprocess, sys, tomllib
args = sys.argv[1:]
with open(os.environ["CALLS"], "a") as calls:
    calls.write("pinned quest " + " ".join(args) + "\\n")
if args[:1] == ["test"]:
    with open("quest.toml", "rb") as manifest:
        tests = tomllib.load(manifest)["tests"]
    for task in [args[i + 1] for i, arg in enumerate(args) if arg == "--only"]:
        if task in os.environ.get("QUEST_FAIL", "").split():
            sys.exit(3)
        env = dict(os.environ, QUEST_UNITS="units")
        status = subprocess.run(["bash", "-eo", "pipefail", "-c", tests[task]["run"]], env=env).returncode
        if status:
            sys.exit(status)
"""


class QueryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        (self.repo / "sh").mkdir(parents=True)
        for script in ("dispatch.sh", "changed.sh", "local.sh", "quest.sh", "ls-files.sh", "flake-inputs.py"):
            shutil.copy(ROOT / "sh" / script, self.repo / "sh" / script)
        shutil.copy(ROOT / "quest.toml", self.repo / "quest.toml")
        # The stubs belong in the base so they do not widen every test's diff.
        shell = self.repo / "sh/shell.sh"
        shell.write_text("#!/usr/bin/env bash" + LISTS)
        shell.chmod(0o755)
        for script in (
            "large-files.sh",
            "license-notices.sh",
            "migrate.sh",
            "text.sh",
        ):
            path = self.repo / "sh" / script
            path.write_text("#!/bin/sh\nexit 0\n")
            path.chmod(0o755)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for command in (
            "bash",
            "git",
            "sort",
            "mktemp",
            "rm",
            "grep",
            "cat",
            "sed",
            "tr",
            "xargs",
            "sleep",
            "awk",
            "env",
            "mkdir",
            "mv",
            "realpath",
            "ps",
            "seq",
            "tail",
            "tee",
            "python3",
        ):
            (self.bin / command).symlink_to(shutil.which(command))
        self.env = dispatch_env(
            LOCAL_SUPERVISED="1",
            PATH=str(self.bin),
            GIT_CONFIG_NOSYSTEM="1",
            GIT_CONFIG_GLOBAL=os.devnull,
            BASH_ENV=os.devnull,
            CI_STRICT="1",
        )
        self.cpus(8)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "test")
        self.git("config", "user.email", "test@example.com")
        self.git("config", "commit.gpgsign", "false")
        self.git("add", ".")
        self.git("commit", "-qm", "base")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.git("update-ref", "refs/remotes/origin/release", "HEAD")

    def cpus(self, count):
        """Gives the host this many CPUs."""
        getconf = self.bin / "getconf"
        getconf.write_text(f"#!{shutil.which('bash')}\necho {count}\n")
        getconf.chmod(0o755)

    def git(self, *args):
        return subprocess.run(
            ["git", *args], cwd=self.repo, env=self.env, text=True, capture_output=True, check=True
        ).stdout.strip()

    def change(self, path):
        file = self.repo / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(file.read_text() + "\n" if file.exists() else "changed\n")

    def run_query(self, job="ci", base="origin/main"):
        return subprocess.run(
            ["bash", "sh/dispatch.sh", job if job == "ci" else f"ci-{job}", base, "--query"],
            cwd=self.repo,
            env=self.env,
            text=True,
            capture_output=True,
        )

    def expect(self, needed, job="ci", base="origin/main", rust=None):
        result = self.run_query(job, base)
        self.assertEqual(result.returncode, 0, result.stderr)
        output = dict(line.split("=") for line in result.stdout.splitlines())
        self.assertEqual(set(output), {"needed", "rust"})
        self.assertEqual(output["needed"], str(needed).lower())
        if rust is not None:
            self.assertEqual(output["rust"], str(rust).lower())
        self.assertNotIn("missing", result.stderr)
        self.assertNotIn("skipping", result.stderr)

    def test_quest_only_has_no_tests_but_keeps_repository_lints(self):
        self.change("quest/m1/example.md")
        self.expect(True, rust=True)

    def test_quest_check_uses_path(self):
        self.change("quest/m1/example.md")
        calls = self.run_ci()
        self.assertIn("pinned quest check", calls)

    def test_biome_checks_files_outside_the_js_impact_map(self):
        for path in ("cpp/moq/FFI_SHA256.json", "sh/gh/setup.test.ts"):
            with self.subTest(path=path):
                self.change(path)
                calls = self.run_ci()
                self.assertTrue(any(call.split()[0] == "biome" for call in calls), calls)
                self.assertFalse(any(call.startswith("pinned quest test --only js-") for call in calls), calls)
                (self.repo / path).unlink()

    def test_host_toolchains_run_modules_without_quest(self):
        # quest test needs the dev shell's quest and Nix; a host toolchain runs each module's own command.
        self.change("js/net/src/index.ts")
        self.change("go/example.go")
        self.stub_ci()
        self.env.pop("IN_MOQ_DEV_SHELL")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, ALLOW_HOST_TOOLCHAIN="1"),
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertFalse(any(call.startswith("pinned quest test") for call in calls), calls)
        self.assertTrue(any(call.startswith("js check-changed ") for call in calls), calls)
        self.assertIn("go check", calls)

    def test_rust_cache_follows_modules_that_compile_rust(self):
        # The always-on gh check runs xtask. Exclude it and tooling to exercise
        # whether the selected language itself needs the Rust cache.
        self.env["CHECK_MODULES"] = "-gh -tooling"
        for path, rust in (
            ("rs/moq-net/src/lib.rs", True),
            ("py/moq-rs/example.py", True),
            ("js/net/src/index.ts", False),
            ("kt/example.kt", True),
            ("infra/moq-sh/install.sh", False),
            (".github/workflows/queue.yml", False),
        ):
            with self.subTest(path=path):
                self.change(path)
                self.expect(True, rust=rust)
                (self.repo / path).unlink()
        self.expect(True, base="--all", rust=True)

    def test_cargo_configuration_selects_rust(self):
        for path in (".cargo/config.toml", ".cargo/config"):
            with self.subTest(path=path):
                self.change(path)
                self.expect(True, rust=True)
                calls = self.run_ci()
                self.assertTrue(any(call.startswith("rs lint-changed ") for call in calls), calls)
                self.assertTrue(any(call.startswith("rs test-changed ") for call in calls), calls)
                (self.repo / path).unlink()

    def test_interop_clients_run_their_bindings_check(self):
        for client, module in (("cpp", "cpp"), ("go", "go"), ("python", "py")):
            with self.subTest(client=client):
                path = f"test/interop/clients/{client}/client"
                self.change(path)
                self.assertIn(f"{module} check", self.run_ci())
                (self.repo / path).unlink()

    def test_generator_pin_checks_the_bindings_it_renders(self):
        self.change("rs/uniffi-bindgen/Cargo.toml")
        calls = self.run_ci()
        for module in ("py", "kt", "swift"):
            self.assertIn(f"{module} check", calls)
        self.assertNotIn("go check", calls)

    def test_selected_tests_do_not_depend_on_installed_tools(self):
        for path in (
            "js/net/src/index.ts",
            "rs/moq-net/src/lib.rs",
            "py/moq-rs/example.py",
            "doc/concept/example.md",
            "test/example.ts",
        ):
            with self.subTest(path=path):
                self.change(path)
                self.expect(True)
                (self.repo / path).unlink()

    def test_orchestration_and_all_select_work(self):
        self.expect(True, base="--all", rust=True)
        self.change("justfile")
        self.expect(True, rust=True)

    def test_working_tree_changes_and_deletions_count(self):
        self.change("rs/moq-net/src/lib.rs")
        self.git("add", ".")
        self.git("commit", "-qm", "source")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        (self.repo / "rs/moq-net/src/lib.rs").unlink()
        self.expect(True)

    def test_release_pr_base_and_merge_group_base(self):
        self.env["GITHUB_BASE_REF"] = "release"
        self.expect(True, base="", rust=True)
        # The entry queued ahead changes Rust and has not merged; this one changes a quest.
        self.change("rs/moq-net/src/lib.rs")
        self.git("add", ".")
        self.git("commit", "-qm", "queued source")
        self.change("quest/m1/example.md")
        # Check's merge group base: a passing head can merge the entry ahead, so it selects that too.
        self.expect(True, base="origin/main", rust=True)
        self.expect(True, base="origin/release")

    def test_invalid_base_fails_instead_of_reporting_no_work(self):
        result = self.run_query(base="missing")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("needed=", result.stdout)
        self.assertIn("cannot resolve merge-base", result.stderr)

    def test_execution_still_requires_dev_shell(self):
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"], cwd=self.repo, env=self.env, text=True, capture_output=True
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("run inside the Nix dev shell", result.stderr)

    def stub_ci(self, just=""):
        for tool in (
            "bun",
            "python3",
            "cargo",
            "release-plz",
            "jq",
            "shellcheck",
            "shfmt",
            "taplo",
            "nixfmt",
            "actionlint",
            "zizmor",
            "quest",
            "nix",
            "c++",
            "cc",
            "clang-format",
            "cmake",
            "dash",
            "go",
            "gradle",
            "java",
            "kramdown-rfc",
            "ktfmt",
            "pkg-config",
            "uniffi-bindgen-cpp",
            "clippy-driver",
            "dpkg-deb",
            "nfpm",
            "rpm",
            "ruff",
            "uniffi-bindgen-go",
            "uv",
            "xml2rfc",
            "zig",
            "cargo-deny",
            "rumdl",
        ):
            path = self.bin / tool
            # Replace, never write through, a symlink to the host's tool.
            path.unlink(missing_ok=True)
            path.write_text("#!/bin/sh\nexit 0\n")
            path.chmod(0o755)
        # Dispatch reads the flake.lock diff itself, so that script stays real.
        python = self.bin / "python3"
        python.write_text(f'#!/bin/sh\n[ "$1" != sh/flake-inputs.py ] || exec {shutil.which("python3")} "$@"\n')
        path = self.bin / "just"
        path.write_text('#!/usr/bin/env bash\nprintf "%s\\n" "$*" >>"$CALLS"\n' + just)
        path.chmod(0o755)
        nix = self.bin / "nix"
        nix.write_text('#!/usr/bin/env bash\nprintf "nix %s\\n" "$*" >>"$CALLS"\n')
        nix.chmod(0o755)
        quest = self.bin / "quest"
        quest.write_text(QUEST.format(python=sys.executable))
        quest.chmod(0o755)
        self.env.update(IN_MOQ_DEV_SHELL="1", CALLS=str(self.root / "calls"))
        (self.root / "calls").unlink(missing_ok=True)

    def run_ci(self, base="origin/main", just=""):
        self.stub_ci(just)
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", base], cwd=self.repo, env=self.env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return (self.root / "calls").read_text().splitlines()

    def test_deny_policy_alone_runs_its_bans_without_the_rust_build(self):
        self.change("deny.toml")
        calls = self.run_ci()
        self.assertIn("rs bans", calls)
        self.assertFalse(any(call.startswith(("rs lint-changed", "rs test-changed")) for call in calls), calls)

    def test_carla_bridge_follows_its_own_files_and_the_toolchain(self):
        for path, checked in (
            ("demo/carla/bridge/src/main.rs", True),
            ("demo/justfile", True),
            # Weekly release's `just gate` checks the demos against rs/.
            ("rs/dep/src/lib.rs", False),
            ("rs/dep/Cargo.toml", False),
            ("clippy.toml", True),
            ("rust-toolchain.toml", True),
            ("Cargo.toml", True),
        ):
            with self.subTest(path=path):
                self.change(path)
                self.assertEqual("carla bridge-check" in self.run_ci(), checked)
                (self.repo / path).unlink()

    def test_relay_free_checks_follow_producer_and_demo_changes(self):
        for path, rust, smoke in (
            ("demo/relay-free/src/main.rs", True, True),
            ("demo/relay-free/src/main.ts", False, True),
            ("demo/justfile", True, True),
            ("rs/dep/src/lib.rs", False, False),
            ("clippy.toml", True, False),
            ("js/watch/src/video/decoder.ts", False, False),
        ):
            with self.subTest(path=path):
                self.change(path)
                calls = self.run_ci()
                self.assertEqual("relay-free rust-check" in calls, rust)
                self.assertEqual("relay-free smoke" in calls, smoke)
                (self.repo / path).unlink()
        calls = self.run_ci("--all")
        for recipe in ("carla bridge-check", "relay-free rust-check", "relay-free smoke"):
            self.assertIn(recipe, calls)

    def test_rust_snippets_follow_the_docs_that_hold_them(self):
        self.stub_ci()
        python = self.bin / "python3"
        python.write_text(python.read_text() + 'echo "python3 $*" >>"$CALLS"\n')
        for path, checked in (
            ("doc/lib/rs/index.md", True),
            ("doc/lib/snippets/rust.txt", True),
            ("rs/moq-net/README.md", True),
            ("rs/kio/macros/README.md", True),
            ("rust-toolchain.toml", True),
            ("rs/moq-net/src/lib.rs", False),
            ("Cargo.lock", False),
            ("--all", True),
        ):
            with self.subTest(path=path):
                (self.root / "calls").unlink(missing_ok=True)
                if path != "--all":
                    self.change(path)
                result = subprocess.run(
                    ["bash", "sh/dispatch.sh", "ci", path if path == "--all" else "origin/main"],
                    cwd=self.repo,
                    env=self.env,
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = (self.root / "calls").read_text().splitlines()
                self.assertEqual("python3 doc/lib/snippets/check.py rust" in calls, checked, calls)
                if path != "--all":
                    (self.repo / path).unlink()

    def test_python_demos_follow_the_moq_wrapper_they_type_check_against(self):
        for path, checked in (
            ("py/moq-rs/moq/__init__.py", {"carla check"}),
            ("demo/python/python.sh", {"carla check"}),
            ("py/moq-ffi/README.md", set()),
        ):
            with self.subTest(path=path):
                self.change(path)
                self.assertEqual({call for call in self.run_ci() if call in ("carla check",)}, checked)
                (self.repo / path).unlink()

    def test_check_and_ci_reject_em_dashes_outside_the_diff(self):
        self.stub_ci()
        shutil.copy(ROOT / "sh/text.sh", self.repo / "sh/text.sh")
        self.change("doc/unchanged.md")
        (self.repo / "doc/unchanged.md").write_text("old text \u2014 still checked\n")
        self.git("add", ".")
        self.git("commit", "-qm", "existing text")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.change("quest/m1/example.md")
        for action in ("check", "ci"):
            with self.subTest(action=action):
                result = subprocess.run(
                    ["bash", "sh/dispatch.sh", action, "origin/main"],
                    cwd=self.repo,
                    env=self.env,
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("doc/unchanged.md:1:", result.stdout)
                self.assertIn(f"{action}: check text failed", result.stderr)

    def test_ci_requires_its_tool_stubs_even_when_the_host_has_them(self):
        self.stub_ci()
        (self.bin / "zizmor").unlink()
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=self.env,
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("these tools are missing: zizmor", result.stderr)

    def test_failure_keeps_running_lanes_and_starts_remaining_modules(self):
        # The failed lane finishes before go releases the two parked lanes.
        # No timing assumption can make cancellation look like completion.
        blocked = {}
        for name, call in (("rs", '"rs test-changed "*'), ("cpp", '"cpp check"')):
            started = self.root / f"{name}.started"
            released = self.root / f"{name}.released"
            os.mkfifo(started)
            os.mkfifo(released)
            blocked[name] = (call, started, released)
        stub = "".join(
            f'    {call}) echo >"{started}"; read -r <"{released}" ;;\n' for call, started, released in blocked.values()
        )
        reads = "; ".join(f'read -r <"{started}"' for _, started, _ in blocked.values())
        releases = "; ".join(f'echo >"{released}"' for _, _, released in blocked.values())
        self.stub_ci(f'case "$*" in\n{stub}    "biome"*) {reads}; exit 3 ;;\n    "go check") {releases} ;;\nesac\n')
        self.change("rs/moq-ffi/src/lib.rs")
        self.change("js/net/src/index.ts")
        self.change("sh/example.sh")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=self.env,
            text=True,
            capture_output=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("ci: check biome failed", result.stderr)
        self.assertRegex(result.stderr, r"\d+  check biome \(failed\)")
        self.assertNotIn("(cancelled)", result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertIn("go check", calls)
        # Queued behind the parked rs test in the rust lane.
        self.assertTrue(any(call.startswith("rs cross-lint-changed ") for call in calls), calls)
        self.assertIn("kt check", calls)

    def test_fail_fast_cancels_running_lanes_and_starts_no_more(self):
        # The land gate opts in: the parked lanes never finish on their own, so
        # only the cancellation can end the run.
        blocked = {}
        for name, call in (("rs", '"rs test-changed "*'), ("cpp", '"cpp check"')):
            started = self.root / f"{name}.started"
            released = self.root / f"{name}.released"
            os.mkfifo(started)
            os.mkfifo(released)
            blocked[name] = (call, started, released)
        stub = "".join(
            f'    {call}) echo >"{started}"; read -r <"{released}" ;;\n' for call, started, released in blocked.values()
        )
        reads = "; ".join(f'read -r <"{started}"' for _, started, _ in blocked.values())
        self.stub_ci(f'case "$*" in\n{stub}    "biome"*) {reads}; exit 3 ;;\nesac\n')
        self.change("rs/moq-ffi/src/lib.rs")
        self.change("js/net/src/index.ts")
        self.change("sh/example.sh")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, CHECK_FAIL_FAST="1"),
            text=True,
            capture_output=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("ci: check biome failed", result.stderr)
        self.assertRegex(result.stderr, r"\d+  test rs \(cancelled\)")
        self.assertRegex(result.stderr, r"\d+  check cpp \(cancelled\)")
        self.assertNotIn("ci: test rs failed", result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertNotIn("go check", calls)
        self.assertFalse(any(call.startswith("rs cross-lint-changed ") for call in calls), calls)

    def test_a_slow_non_blocking_reader_delays_the_output_instead_of_failing_it(self):
        # The pipe starts full, and stays full while the run starts its lanes and
        # after that while it prints a log larger than the 1 MiB a pipe can grow
        # to, since GNU cat enlarges the pipe it writes to.
        self.stub_ci('case "$*" in "cpp check") printf "%03000000d\\nlast line\\n" 0 ;; "go check") exit 3 ;; esac\n')
        self.change("rs/moq-ffi/src/lib.rs")
        reader, writer = os.pipe()
        self.addCleanup(os.close, reader)
        os.set_blocking(writer, False)
        filler = 0
        with contextlib.suppress(BlockingIOError):
            while True:
                filler += os.write(writer, b"." * 4096)
        run = subprocess.Popen(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"], cwd=self.repo, env=self.env, stdout=writer, stderr=writer
        )
        os.close(writer)
        with contextlib.suppress(subprocess.TimeoutExpired):
            run.wait(timeout=2)
        output = b""
        while chunk := os.read(reader, 65536):
            output += chunk
            time.sleep(0.005)
        text = output[filler:].decode()
        self.assertEqual(run.wait(timeout=60), 3, text[-2000:])
        # Lanes announce their phases between chunks of the log, so it is not contiguous.
        self.assertGreaterEqual(text.count("0"), 3000000)
        self.assertIn("\nlast line\n", text)
        self.assertIn("ci: check cpp passed in ", text)
        self.assertIn("  check go (failed)\n", text)
        self.assertIn("  whole run\n", text)
        self.assertIn("ci: check go failed\n", text)

    def test_times_record_each_phases_wall_and_child_cpu(self):
        # The busy loop runs in a child of the phase, so only waited-for children count.
        self.stub_ci('case "$*" in "gh check") i=0; while ((i < 300000)); do i=$((i + 1)); done ;; esac\n')
        self.change("quest/m1/example.md")
        times = self.root / "times"
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, CHECK_JOBS="1", CHECK_TIMES=str(times)),
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        rows = [line.split(" ", 2) for line in times.read_text().splitlines()]
        cpu = {label: int(milliseconds) for _, milliseconds, label in rows}
        self.assertEqual(rows[-1][2], "whole run")
        self.assertGreater(cpu["check gh"], 50)
        self.assertLess(cpu["check quest"], cpu["check gh"])
        self.assertEqual(cpu["whole run"], sum(cpu.values()) - cpu["whole run"])
        self.assertRegex(result.stderr, r"\d+ +\d+  check gh\n")

    def test_fail_fast_stops_a_serial_run_at_the_first_failure(self):
        self.stub_ci('case "$*" in "gh check") exit 4 ;; esac\n')
        self.change("js/net/src/index.ts")
        self.change("kt/Example.kt")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, CHECK_JOBS="1", CHECK_FAIL_FAST="1", QUEST_FAIL="js-check"),
            text=True,
            capture_output=True,
        )
        self.assertNotEqual(result.returncode, 0, result.stderr)
        failures = [line for line in result.stderr.splitlines() if line.startswith("ci: ") and line.endswith(" failed")]
        self.assertEqual(len(failures), 1, result.stderr)

    def test_failure_continues_independent_modules_in_the_same_lane(self):
        for jobs in ("1", "3"):
            with self.subTest(jobs=jobs):
                self.stub_ci('case "$*" in "js dead-code") exit 4 ;; esac\n')
                self.change("js/net/src/index.ts")
                self.change("kt/Example.kt")
                result = subprocess.run(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=dict(self.env, CHECK_JOBS=jobs, QUEST_FAIL="js-check"),
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertIn("ci: check js failed", result.stderr)
                self.assertIn("ci: check dead_code failed", result.stderr)
                calls = (self.root / "calls").read_text().splitlines()
                self.assertIn("js dead-code", calls)
                self.assertIn("kt check", calls)
                self.assertFalse(any(call.startswith("pinned quest test --only js-test ") for call in calls))

    def test_check_skips_a_memo_phase_that_passed_on_the_same_inputs(self):
        self.env.pop("CI_STRICT")
        calls = self.root / "calls"

        def run(action="check", fail=False, zig="", **env):
            self.stub_ci('case "$*" in "rs test-changed "*) exit 5 ;; esac\n' if fail else "")
            with (self.bin / "zig").open("a") as file:
                file.write(zig)
            result = subprocess.run(
                ["bash", "sh/dispatch.sh", action, "origin/main"],
                cwd=self.repo,
                env=dict(self.env, **env),
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 5 if fail else 0, result.stderr)
            return {" ".join(call.split(" ")[:2]) for call in calls.read_text().splitlines()} & rust_all

        rust_local = {"rs lint-changed", "rs test-changed"}
        rust_all = rust_local | {"rs cross-lint-changed", "rs send-depth-changed"}
        self.change("rs/dep/src/lib.rs")
        # Local `just check` skips strict-only modules; each phase that passed
        # is remembered, and a failure never is.
        self.assertEqual(run(fail=True), rust_local)
        self.assertEqual(run(), {"rs test-changed"})
        self.assertEqual(run(), set())
        # Committing changes no file, and dispatcher/gate/harness/nextest
        # profile controls steer no check coverage.
        self.git("add", "-A")
        self.git("commit", "-qm", "work")
        self.assertEqual(
            run(
                CHECK_JOBS="1",
                NEXTEST_PROFILE="ci",
                NEXTEST_NO_FAIL_FAST="1",
                QUEST_GATE_OWNER_GROUP="99999",
                CPU_PRESSURE_WATCH="/tmp/pressure",
                ANTIGRAVITY_SOURCE_METADATA='{"stepIndex":1}',
            ),
            set(),
        )
        # A file anywhere in the tree runs every phase again, even one that no
        # pattern selects rs by: moq-net's tests run test/interop's scripts,
        # which import js/. The second edit leaves the diff's paths as they
        # were, so only the file's content changed.
        self.change("js/net/src/index.ts")
        self.assertEqual(run(), rust_local)
        self.assertEqual(run(), set())
        self.change("js/net/src/index.ts")
        self.assertEqual(run(), rust_local)
        # Unrelated env vars still invalidate the memo.
        self.assertEqual(run(RUSTFLAGS="-Dwarnings"), rust_local)
        self.assertEqual(run(RUSTFLAGS="-Dwarnings"), set())
        self.assertEqual(run(RUSTFLAGS="-Dwarnings", UNFORESEEN="1"), rust_local)
        self.change("rs/dep/src/lib.rs")
        self.assertEqual(run(), rust_local)
        self.assertEqual(run(CHECK_RERUN="1"), rust_local)
        # CI_STRICT stays in the key, so `just ci` never reuses a non-strict
        # `just check` pass and runs the strict-only modules too.
        self.assertEqual(run("ci", CI_STRICT="1", NEXTEST_PROFILE="ci"), rust_all)
        # Matching CI_STRICT reuses the strict pass even when NEXTEST_PROFILE
        # (`default` vs `ci`) or action (`check` vs `ci`) differs, while other
        # nextest profiles (such as `sweep`) stay distinct and a tool upgrade
        # invalidates only the module using that tool.
        self.assertEqual(run("ci", CI_STRICT="1", NEXTEST_PROFILE="ci"), set())
        self.assertEqual(run("check", CI_STRICT="1", NEXTEST_PROFILE="default"), set())
        self.assertEqual(run("check", CI_STRICT="1"), set())
        self.assertEqual(run("check", CI_STRICT="1", NEXTEST_PROFILE="sweep"), rust_all)
        self.assertEqual(run("ci", CI_STRICT="1", NEXTEST_PROFILE="ci"), rust_all)
        self.assertEqual(run("ci", CI_STRICT="1", zig="# upgraded\n"), {"rs cross-lint-changed"})
        self.assertEqual(run("ci", CI_STRICT="1"), {"rs cross-lint-changed"})
        # GitHub Actions never skips a memo phase.
        self.assertEqual(run("ci", CI_STRICT="1", GITHUB_ACTIONS="true"), rust_all)
        self.assertEqual(run("ci", CI_STRICT="1"), set())
        # A failure forgets the pass, under CHECK_RERUN and `just ci` alike,
        # while CHECK_RERUN still records the phases that passed.
        self.assertEqual(run("ci", fail=True, CI_STRICT="1", CHECK_RERUN="1"), rust_all)
        self.assertEqual(run("ci", CI_STRICT="1"), {"rs test-changed"})
        self.assertEqual(run("ci", CI_STRICT="1"), set())
        self.assertEqual(run("ci", fail=True, CI_STRICT="1", CHECK_RERUN="1"), rust_all)
        self.assertEqual(run(), rust_local)

    def test_strict_modules_skip_local_check_unless_named_or_strict(self):
        self.stub_ci()
        self.change("rs/dep/src/lib.rs")
        env = dict(self.env)
        env.pop("CI_STRICT")
        # Local `just check` skips the strict-only modules.
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "check", "origin/main"], cwd=self.repo, env=env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        strict = ("rs cross-lint-changed ", "rs send-depth-changed ")
        self.assertFalse(any(call.startswith(strict) for call in calls), calls)
        # Explicitly naming rs_cross in CHECK_MODULES runs it even without CI_STRICT.
        (self.root / "calls").unlink()
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "check", "origin/main"],
            cwd=self.repo,
            env=dict(env, CHECK_MODULES="rs_cross"),
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertTrue(any(call.startswith("rs cross-lint-changed ") for call in calls), calls)
        # `--query` still reports rust=true for flake-only diffs (via rs_cross).
        (self.repo / "rs/dep/src/lib.rs").unlink()
        self.change("flake.lock")
        self.expect(True, rust=True)

    def test_local_check_runs_the_full_flake_without_a_probe(self):
        self.stub_ci()
        self.change("flake.nix")
        self.env.pop("CI_STRICT")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "check", "origin/main"],
            cwd=self.repo,
            env=self.env,
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("(skipped)", result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertIn("nix flake check --print-build-logs", calls)
        self.assertFalse(any(call.startswith("nix build ") for call in calls), calls)

    def test_strict_ci_runs_the_full_flake(self):
        self.change("flake.nix")
        calls = self.run_ci()
        self.assertIn("nix flake check --print-build-logs", calls)
        self.assertFalse(any(call.startswith("nix build ") for call in calls))
        nix = self.bin / "nix"
        nix.write_text(nix.read_text() + "exit 77\n")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"], cwd=self.repo, env=self.env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 77, result.stderr)
        self.assertNotIn("(skipped)", result.stderr)
        self.assertIn("ci: check flake failed", result.stderr)

    def test_terminating_the_run_stops_the_running_phase(self):
        started = self.root / "started"
        os.mkfifo(started)
        pid = self.root / "pid"
        self.stub_ci(f'''case "$*" in
    "rs lint-changed "*) echo $$ >"{pid}"; echo "waiting for a lock"; echo >"{started}"; exec sleep 600 ;;
esac
''')
        self.change("rs/kio/src/clock/mod.rs")
        for jobs in ("1", "3"):
            with self.subTest(jobs=jobs):
                run = subprocess.Popen(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=dict(self.env, CHECK_JOBS=jobs),
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                )
                started.read_text()
                # The stub announces itself before it execs sleep, which the
                # process tree below must show, so wait for that exec.
                stub = ["ps", "-o", "args=", "-p", pid.read_text().strip()]
                deadline = time.monotonic() + 60
                while subprocess.run(stub, text=True, capture_output=True).stdout.strip() != "sleep 600":
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
                # A job timeout can kill the run without a signal it traps, so
                # a buffered lane names its running phase before the phase ends.
                live = b""
                try:
                    if jobs != "1":
                        deadline = time.monotonic() + 60
                        while b"ci: check rs started\n" not in live:
                            readable, _, _ = select.select([run.stderr], [], [], max(0, deadline - time.monotonic()))
                            self.assertTrue(readable, live.decode(errors="replace"))
                            chunk = os.read(run.stderr.fileno(), 4096)
                            self.assertTrue(chunk, live.decode(errors="replace"))
                            live += chunk
                finally:
                    run.terminate()
                    stdout, rest = run.communicate(timeout=60)
                    stdout, stderr = stdout.decode(), (live + rest).decode()
                self.assertEqual(run.returncode, 143, stderr)
                self.assertRegex(stderr, r"\d+  check rs \(cancelled\)")
                with self.assertRaises(ProcessLookupError):
                    os.kill(int(pid.read_text()), 0)
                if jobs != "1":
                    # A buffered lane cut off by TERM prints what it waits on:
                    # its processes, then the output it had buffered.
                    self.assertIn("ci: lane rust was still running", stderr)
                    self.assertRegex(stdout, rf"(?m)^ +{pid.read_text().strip()} [0-9:]+ sleep 600$")
                    self.assertIn("waiting for a lock", stdout)

    def test_terminating_just_before_a_phase_forks_its_command_stops_it(self):
        # PS4 expands in the phase's shell after its last pending-trap check and
        # before it forks a foreground command. The hook sends the lane's
        # process group the TERM a cancel delivers, then blocks until that TERM
        # kills it, so the TERM is pending when the shell would fork rs's lint.
        # Signalling the group rather than the dispatcher keeps the dispatcher's
        # own lane-launch window out of this test.
        script = (self.repo / "sh/dispatch.sh").read_text().splitlines()
        line = next(n for n, text in enumerate(script, 1) if text.lstrip().startswith("check:rs)"))
        hook = self.root / "hook.sh"
        hook.write_text(f"""exec 9>/dev/null
BASH_XTRACEFD=9
declare -A hook=([dispatch.sh:{line}]=1)
PS4='${{hook[${{BASH_SOURCE##*/}}:$LINENO]:+$(kill -TERM 0; exec sleep 600)}}'
set -x
""")
        pid = self.root / "pid"
        self.stub_ci(f'''case "$*" in
    "rs lint-changed "*) echo $$ >"{pid}"; exec sleep 600 ;;
esac
''')
        self.change("rs/kio/src/clock/mod.rs")
        for jobs in ("1", "3"):
            with self.subTest(jobs=jobs):
                pid.unlink(missing_ok=True)
                run = subprocess.Popen(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=dict(self.env, CHECK_JOBS=jobs, BASH_ENV=str(hook)),
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.PIPE,
                )
                try:
                    stderr = run.communicate(timeout=60)[1].decode()
                finally:
                    run.kill()
                    if pid.exists():
                        with contextlib.suppress(ProcessLookupError):
                            os.kill(int(pid.read_text()), signal.SIGKILL)
                self.assertEqual(run.returncode, 143, stderr)
                self.assertRegex(stderr, r"\d+  check rs \(cancelled\)")
                if pid.exists():
                    with self.assertRaises(ProcessLookupError):
                        os.kill(int(pid.read_text()), 0)

    def test_formatters_get_the_listed_files(self):
        # A deleted tracked file is listed by git but skipped.
        self.change("justfile")
        self.change("demo/justfile")
        self.git("add", "demo/justfile")
        self.git("commit", "-qm", "demo")
        (self.repo / "demo/justfile").unlink()
        calls = self.run_ci()
        self.assertIn("--fmt --check --justfile justfile", calls)
        self.assertFalse(any("demo/justfile" in call for call in calls), calls)

    def test_ci_runs_one_lint_preamble_and_one_test_pass(self):
        self.change("rs/kio/src/clock/mod.rs")
        calls = self.run_ci()
        self.assertTrue(any(call.startswith("rs lint-changed ") for call in calls), calls)
        self.assertFalse(any(call.startswith("rs check-changed ") for call in calls), calls)
        self.assertEqual(sum(call.startswith("rs lint-changed ") for call in calls), 1)
        self.assertEqual(sum(call.startswith("rs test-changed ") for call in calls), 1)
        self.assertLess(
            next(i for i, call in enumerate(calls) if call.startswith("rs lint-changed ")),
            next(i for i, call in enumerate(calls) if call.startswith("rs test-changed ")),
        )

    def rust_ci(self, just="", **env):
        """Runs ci over every Rust module."""
        self.change("rs/dep/src/inner.rs")
        self.change("demo/justfile")
        self.env.update(env, CHECK_MODULES="rs rs_cross rs_send_depth carla_bridge relay_free_rust relay_free_smoke")
        return [" ".join(call.split()[:2]) for call in self.run_ci(just=just)]

    def test_rust_lane_serializes_every_rust_module(self):
        # They share lane=rust, so they run in strict order.
        self.assertEqual(
            self.rust_ci(CHECK_JOBS="6"),
            [
                "rs lint-changed",
                "rs test-changed",
                "rs cross-lint-changed",
                "rs send-depth-changed",
                "carla bridge-check",
                "relay-free rust-check",
                "relay-free smoke",
            ],
        )

    def test_parallel_rust_gives_each_target_directory_a_lane(self):
        self.env["CHECK_PARALLEL_RUST"] = "1"
        self.assert_parallel_rust(CHECK_JOBS="6")

    def test_a_host_the_size_of_the_queue_runner_runs_rust_lanes_in_parallel(self):
        self.cpus(64)
        self.assert_parallel_rust()

    def assert_parallel_rust(self, **env):
        # The first recipe of each lane waits for the others' to start, so a serial run hangs here
        # until the wait gives up. smoke builds in relay_free_rust's target, so it must come after.
        started = self.root / "started"
        started.mkdir()
        calls = self.rust_ci(
            f"""case "$*" in
    "rs test-changed "*) ;;
    "relay-free smoke") sleep 0.1 ;;
    *)
        : >"{started}/$1-${{2%% *}}"
        for _ in $(seq 600); do
            set -- "{started}"/*
            [ "$#" -lt 5 ] || break
            sleep 0.05
        done
        [ "$#" -eq 5 ] ;;
esac
""",
            **env,
        )
        self.assertEqual(len(calls), 7, calls)
        self.assertLess(calls.index("rs lint-changed"), calls.index("rs test-changed"))
        self.assertLess(calls.index("relay-free rust-check"), calls.index("relay-free smoke"))

    def test_the_cross_lint_and_send_depth_follow_their_flake_pinned_toolchains(self):
        for path, expected in (("flake.lock", True), ("flake.nix", True), ("js/net/src/index.ts", False)):
            with self.subTest(path=path):
                self.change(path)
                calls = self.run_ci()
                (self.repo / path).unlink()
                for recipe in ("rs cross-lint-changed ", "rs send-depth-changed "):
                    self.assertEqual(any(call.startswith(recipe) for call in calls), expected)

    def test_tooling_tests_follow_what_they_read(self):
        for path, expected in (
            ("sh/rs/select.sh", True),
            ("bench/compare.py", True),
            ("test/smoke/runner.py", True),
            ("test/interop/interop.sh", True),
            ("test/lib/harness.sh", True),
            ("rs/moq-gst/smoke.sh", True),
            ("rs/libmoq/native-libs/linux.txt", True),
            (".github/workflows/queue.yml", True),
            (".cargo/config.toml", True),
            (".release-plz.toml", True),
            ("rs/moq-ffi/build.sh", True),
            ("go/wrapper/VERSION", True),
            ("Cargo.lock", True),
            (".config/hakari.toml", True),
            ("packaging/moq-cli/nfpm.yaml", True),
            ("package.json", True),
            ("bun.lock", True),
            ("rs/moq-net/verify/resume/ThreeRoutes.cfg", True),
            ("js/net/bench/fills.ts", True),
            ("js/justfile", True),
            ("flake.lock", True),
            ("nix/overlay.nix", True),
            ("rs/moq-net/src/lib.rs", False),
        ):
            with self.subTest(path=path):
                self.change(path)
                calls = self.run_ci()
                (self.repo / path).unlink()
                self.assertEqual(any(call.startswith("pinned quest test --tag tooling ") for call in calls), expected)
                # The workflow lints and repository-wide policy still gate every diff.
                self.assertIn("gh check", calls)
        self.assertIn("pinned quest test --tag tooling --all", self.run_ci("--all"))

    def commit_base(self, *paths):
        for path in paths:
            self.change(path)
        self.git("add", ".")
        self.git("commit", "-qm", "files")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")

    def run_lints(self, base="origin/main"):
        """Runs ci and returns each lint's call with the files it was given."""
        listed = self.root / "listed"
        listed.unlink(missing_ok=True)
        self.env["LISTED"] = str(listed)
        self.stub_ci(LISTS)
        for tool in ("rumdl", "taplo", "nixfmt"):
            stub = self.bin / tool
            stub.write_text("#!/usr/bin/env bash" + LISTS)
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", base], cwd=self.repo, env=self.env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return listed.read_text().splitlines() if listed.exists() else []

    def test_repository_lints_check_only_the_changed_files_they_cover(self):
        self.commit_base("doc/a.md", "doc/b.md", "c.toml", "d.nix", "e.json", "f.ts", "g.yml")
        for path in ("doc/a.md", "c.toml", "d.nix", "e.json"):
            self.change(path)
        calls = self.run_lints()
        self.assertIn("rumdl check --quiet -- doc/a.md", calls)
        self.assertIn("taplo format --check c.toml", calls)
        self.assertIn("nixfmt --check d.nix", calls)
        # Biome reads data one file at a time, and finds nothing to check in Markdown.
        self.assertIn("just biome e.json", calls)
        # Any file can be an extensionless script; shell.sh asks shfmt which are.
        self.assertIn("shell.sh check c.toml d.nix doc/a.md e.json", calls)
        self.assertFalse(any(call.startswith("just --fmt") for call in calls), calls)

    def test_a_lint_checks_every_file_when_its_config_or_pin_changes(self):
        self.commit_base("doc/a.md", "doc/b.md", "c.toml", "d.nix", "e.json", "f.ts")
        for path, expected in (
            (".rumdl.toml", ["rumdl check --quiet -- doc/a.md doc/b.md"]),
            ("flake.lock", ["rumdl check --quiet -- doc/a.md doc/b.md", "nixfmt --check d.nix"]),
            # A script change can break a type-aware rule in an unchanged caller.
            ("f.ts", ["just biome"]),
            ("biome.jsonc", ["just biome"]),
            ("sh/shell.sh", ["shell.sh check"]),
            (".editorconfig", ["shell.sh check"]),
        ):
            with self.subTest(path=path):
                existed = (self.repo / path).exists()
                self.change(path)
                calls = self.run_lints()
                if existed:
                    self.git("checkout", "--", path)
                else:
                    (self.repo / path).unlink()
                for prefix in expected:
                    (call,) = [call for call in calls if call.startswith(prefix)]
                    # Unchanged files are in the list too; Biome and shell.sh list them
                    # themselves when given none.
                    if prefix.startswith(("just biome", "shell.sh")):
                        self.assertEqual(call, prefix)
        calls = self.run_lints("--all")
        self.assertIn("rumdl check --quiet -- doc/a.md doc/b.md", calls)
        # The fixture's quest.toml is a TOML file too.
        self.assertIn("taplo format --check c.toml quest.toml", calls)

    def test_a_deleted_file_runs_no_lint(self):
        self.commit_base("doc/a.md", "c.toml")
        (self.repo / "doc/a.md").unlink()
        (self.repo / "c.toml").unlink()
        calls = self.run_lints()
        self.assertFalse(any(call.startswith(("rumdl", "taplo", "just biome", "shell.sh")) for call in calls), calls)

    def test_tooling_tests_get_only_the_paths_they_follow(self):
        self.commit_base("sh/rs/select.sh", "rs/moq-net/src/lib.rs")
        self.change("sh/rs/select.sh")
        self.change("rs/moq-net/src/lib.rs")
        calls = self.run_ci()
        base = self.git("rev-parse", "origin/main").strip()
        self.assertIn(f"pinned quest test --tag tooling --base {base}", calls)
        self.env["CHECK_RERUN"] = "1"
        self.assertIn(f"pinned quest test --tag tooling --no-cache --base {base}", self.run_ci())
        self.env["GITHUB_ACTIONS"] = "true"
        self.assertIn("just gh test sh/rs/select.sh", self.run_lints())
        self.assertIn("just gh test --all", self.run_lints("--all"))

    def test_module_filter_splits_the_gate(self):
        modules = {"rs": ["rs lint-changed --all", "rs test-changed --all"], "-rs": []}
        for filter, expected in modules.items():
            with self.subTest(filter=filter):
                self.env["CHECK_MODULES"] = filter
                calls = self.run_ci("--all")
                # These modules run recipes of rs/justfile too.
                others = ("standalone-locks", "cargo-nix", "cross-lint-changed", "send-depth-changed", "bans")
                rs = [
                    call
                    for call in calls
                    if call.startswith("rs ") and not call.startswith(tuple(f"rs {recipe}" for recipe in others))
                ]
                self.assertEqual(rs, expected)
                # Every other module runs in the job that does not name one.
                self.assertEqual("gh check" in calls, filter.startswith("-"))
        self.env["CHECK_MODULES"] = "rs_shapes"
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "--all"], cwd=self.repo, env=self.env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("CHECK_MODULES names 'rs_shapes'", result.stderr)

    def test_flake_checks_follow_nix_inputs_instead_of_rust_source(self):
        for path, expected in (
            (".cargo/config.toml", True),
            ("rs/moq-net/src/lib.rs", False),
            ("rs/moq-net/Cargo.toml", True),
            ("Cargo.lock", True),
            ("rust-toolchain.toml", True),
            ("flake.lock", True),
            ("nix/runner/hog.py", True),
            ("infra/example.nix", True),
        ):
            with self.subTest(path=path):
                self.change(path)
                calls = self.run_ci()
                (self.repo / path).unlink()
                self.assertEqual("nix flake check --print-build-logs" in calls, expected)
        self.assertIn("nix flake check --print-build-logs", self.run_ci("--all"))

    def test_a_narrow_flake_bump_selects_only_the_modules_reading_it(self):
        lock = json.loads((ROOT / "flake.lock").read_text())
        (self.repo / "flake.lock").write_text(json.dumps(lock))
        self.commit_base()
        # Lock node names shift as inputs nest; nixpkgs is a follows path, not a node.
        root = lock["nodes"]["root"]["inputs"]
        names = {"quest": root["quest"], "swole": root["swole"], "nixpkgs": "nixpkgs"}
        for nodes in (("quest",), ("swole",), ("nixpkgs",)):
            with self.subTest(nodes=nodes):
                bumped = json.loads(json.dumps(lock))
                for node in nodes:
                    bumped["nodes"][names[node]]["locked"]["rev"] = "0" * 40
                (self.repo / "flake.lock").write_text(json.dumps(bumped))
                calls = self.run_ci()
                (self.repo / "flake.lock").write_text(json.dumps(lock))
                rs_cross = any(call.startswith("rs cross-lint-changed ") for call in calls)
                js = any(call.startswith("js ") or " --only js-" in call for call in calls)
                self.assertEqual(rs_cross, nodes == ("nixpkgs",), calls)
                self.assertEqual(js, nodes == ("nixpkgs",), calls)
                self.assertEqual("pinned quest check" in calls, nodes != ("swole",), calls)
                self.assertEqual("nix flake check --print-build-logs" in calls, nodes != ("quest",), calls)
                # swole's binary must match its Cargo.lock pin, which a tooling test checks.
                self.assertEqual(
                    any(call.startswith("pinned quest test --tag tooling ") for call in calls),
                    nodes != ("quest",),
                    calls,
                )
                if nodes == ("swole",):
                    (self.repo / "flake.lock").write_text(json.dumps(bumped))
                    self.env["GITHUB_ACTIONS"] = "true"
                    self.assertIn("just gh test flake.lock", self.run_lints())
                    del self.env["GITHUB_ACTIONS"]
                    (self.repo / "flake.lock").write_text(json.dumps(lock))
        # A bump that also moves the nixpkgs moq follows from quest is a nixpkgs bump.
        bumped = json.loads(json.dumps(lock))
        for node in ("quest", "nixpkgs"):
            bumped["nodes"][node]["locked"]["rev"] = "0" * 40
        (self.repo / "flake.lock").write_text(json.dumps(bumped))
        self.assertTrue(any(call.startswith("rs cross-lint-changed ") for call in self.run_ci()))

    def test_standalone_locks_follow_manifests_outside_rs(self):
        self.change("new/workspace/Cargo.toml")
        self.assertIn("rs standalone-locks --check", self.run_ci())
        self.stub_ci()
        subprocess.run(["bash", "sh/dispatch.sh", "fix", "origin/main"], cwd=self.repo, env=self.env, check=True)
        self.assertIn("rs standalone-locks", (self.root / "calls").read_text().splitlines())

    def test_cargo_nix_follows_what_crate2nix_reads(self):
        for path, expected in (
            ("Cargo.lock", True),
            ("rs/moq-net/src/lib.rs", True),
            ("rs/moq-net/src/session.rs", False),
            ("rs/Cargo.nix", True),
            ("flake.lock", True),
        ):
            with self.subTest(path=path):
                self.change(path)
                calls = self.run_ci()
                (self.repo / path).unlink()
                self.assertEqual("rs cargo-nix --check" in calls, expected)
        self.assertIn("rs cargo-nix --check", self.run_ci("--all"))


if __name__ == "__main__":
    parallel_tests.main(sys.modules[__name__])
