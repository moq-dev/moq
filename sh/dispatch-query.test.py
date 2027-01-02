#!/usr/bin/env python3
"""Exercise pre-setup selection with real diffs and no development toolchain."""

import contextlib
import json
import os
import re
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
from test_env import dispatch_env, real_tool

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

# Keep `quest changed` real. Record other calls, and for `quest test` run each task
# --only names with the `run` script quest.toml gives it, as quest would on a
# cache miss, so a test sees the recipes behind each task. QUEST_FAIL names
# tasks that fail with status 3 instead.
QUEST = """#!{python}
import os, subprocess, sys, tomllib
args = sys.argv[1:]
if args[:1] == ["changed"]:
    os.execv({quest!r}, sys.argv)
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

# Every formal proof sh/dispatch.d/proofs.sh registers; sh/quest-tasks.test.py holds them to the recipes.
PROOFS = {"agda"} | {
    f"{kind}_{crate.replace('-', '_')}"
    for kind, crate in re.findall(r"^proof (\w+) ([\w-]+)", (ROOT / "sh/dispatch.d/proofs.sh").read_text(), re.M)
}
KANI = {name for name in PROOFS if name.startswith("kani_")}
FULL_GATE = {"rs_minimal", "rattle_miri", "dead_code"}


class QueryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        (self.repo / "sh").mkdir(parents=True)
        for script in (
            "dispatch.sh",
            "local.sh",
            "quest.sh",
            "ls-files.sh",
            "flake-inputs.py",
            "workers.sh",
            "rattle-rust.sh",
        ):
            shutil.copy(ROOT / "sh" / script, self.repo / "sh" / script)
        shutil.copytree(ROOT / "sh/dispatch.d", self.repo / "sh/dispatch.d")
        (self.repo / "sh/rs").mkdir()
        (self.repo / "sh/rs/select.sh").write_text(
            '[[ "$1" == test-strict ]] || exit 2\n'
            'if [[ "$2" == --all ]] || grep -q "^rs/moq-uring/" "$2"; then echo strict; fi\n'
        )
        (self.repo / "sh/api-diff").mkdir()
        shutil.copy(ROOT / "sh/api-diff/additive.sh", self.repo / "sh/api-diff")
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
            "quest",
            "jq",
            "sort",
            "mktemp",
            "rm",
            "grep",
            "cat",
            "cp",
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
            (self.bin / command).symlink_to(real_tool(command))
        self.env = dispatch_env(
            LOCAL_SUPERVISED="1",
            PATH=str(self.bin),
            GIT_CONFIG_NOSYSTEM="1",
            GIT_CONFIG_GLOBAL=os.devnull,
            BASH_ENV=os.devnull,
            CI_STRICT="1",
            # Bash keeps an inherited value, so every host tests the Linux-only modules.
            OSTYPE="linux-gnu",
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

    def test_host_toolchains_run_modules_without_quest_test(self):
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

    def test_query_without_base_uses_land_base(self):
        self.env.update(QUEST_LAND_BASE="origin/main", GITHUB_BASE_REF="missing")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "check", "--query"], cwd=self.repo, env=self.env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), ["needed=true", "rust=true"])

    def test_invalid_base_fails_instead_of_reporting_no_work(self):
        result = self.run_query(base="missing")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("needed=", result.stdout)
        self.assertIn("cannot find the merge base of missing and HEAD", result.stderr)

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
            "snek",
        ):
            path = self.bin / tool
            # Replace, never write through, a symlink to the host's tool.
            path.unlink(missing_ok=True)
            path.write_text("#!/bin/sh\nexit 0\n")
            path.chmod(0o755)
        # Dispatch reads the flake.lock diff itself, so that script stays real, as does the one
        # sh/rattle-rust.sh picks its harnesses with, on stdin.
        python = self.bin / "python3"
        python.write_text(
            f'#!/bin/sh\ncase "$1" in sh/flake-inputs.py | -) exec {shutil.which("python3")} "$@" ;; esac\n'
        )
        path = self.bin / "just"
        path.write_text('#!/usr/bin/env bash\nprintf "%s\\n" "$*" >>"$CALLS"\n' + just)
        path.chmod(0o755)
        nix = self.bin / "nix"
        nix.write_text('#!/usr/bin/env bash\nprintf "nix %s\\n" "$*" >>"$CALLS"\n')
        nix.chmod(0o755)
        quest = self.bin / "quest"
        quest.write_text(QUEST.format(python=sys.executable, quest=real_tool("quest")))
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
            env=dict(self.env, CHECK_JOBS="3"),
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("these tools are missing: zizmor", result.stderr)

    def test_failure_keeps_running_lanes_and_starts_remaining_modules(self):
        # The failed lane releases the shared binding lane after both parked
        # lanes have started. No timing assumption can make cancellation look
        # like completion.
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
        self.stub_ci(f'case "$*" in\n{stub}    "biome"*) {reads}; {releases}; exit 3 ;;\nesac\n')
        self.change("rs/moq-ffi/src/lib.rs")
        self.change("go/wrapper/moq.go")
        self.change("kt/moq/build.gradle.kts")
        self.change("js/net/src/index.ts")
        self.change("sh/example.sh")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, CHECK_JOBS="3"),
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
        self.change("go/wrapper/moq.go")
        self.change("kt/moq/build.gradle.kts")
        self.change("js/net/src/index.ts")
        self.change("sh/example.sh")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, CHECK_JOBS="3", CHECK_FAIL_FAST="1"),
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

    def queue_run(self, just):
        """A failing merge-queue run of a root manifest change, with these `just` stubs."""
        self.stub_ci(just)
        self.change("Cargo.toml")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, GITHUB_ACTIONS="true", CHECK_JOBS="6", CHECK_PARALLEL_RUST="1", CHECK_FAIL_FAST="1"),
            text=True,
            capture_output=True,
            timeout=60,
        )
        self.assertNotEqual(result.returncode, 0, result.stderr)
        # The lines `quest land` reads failed units from.
        units = [line for line in result.stdout.splitlines() if line.startswith("quest: ")]
        return result, units, (self.root / "calls").read_text().splitlines()

    def test_a_stale_standalone_lock_is_the_one_unit_the_queue_reports(self):
        # Every other lane would fail too, as a `--locked` build does on the same stale lock.
        result, units, calls = self.queue_run("exit 5\n")
        self.assertEqual(result.returncode, 5, result.stderr)
        self.assertEqual(units, ["quest: standalone_locks failed"])
        self.assertIn("::error::ci: check standalone_locks failed", result.stdout)
        self.assertEqual(calls, ["rs standalone-locks --check"])

    def test_another_failure_reports_no_unit_to_regenerate(self):
        result, units, calls = self.queue_run('case "$*" in "rs standalone-locks"*) ;; *) exit 5 ;; esac\n')
        self.assertEqual(units, [], result.stdout)
        self.assertEqual(calls[0], "rs standalone-locks --check")

    def test_fix_relocks_after_the_rust_fixes_edit_manifests(self):
        self.stub_ci()
        self.change("Cargo.toml")
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "fix", "origin/main"],
            cwd=self.repo,
            env=self.env,
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        rust = next(i for i, call in enumerate(calls) if call.startswith("rs fix-changed "))
        self.assertLess(rust, calls.index("rs standalone-locks"))

    def test_a_manifest_edit_runs_quest_check(self):
        with (self.repo / "quest.toml").open("a") as manifest:
            manifest.write("# edited\n")
        self.assertIn("pinned quest check", self.run_ci())

    def test_a_slow_non_blocking_reader_delays_the_output_instead_of_failing_it(self):
        # The pipe starts full, and stays full while the run starts its lanes and
        # after that while it prints a log larger than the 1 MiB a pipe can grow
        # to, since GNU cat enlarges the pipe it writes to.
        self.stub_ci('case "$*" in "cpp check") printf "%03000000d\\nlast line\\n" 0 ;; "go check") exit 3 ;; esac\n')
        self.change("rs/moq-ffi/src/lib.rs")
        self.change("go/wrapper/moq.go")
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
        self.stub_ci('case "$*" in "gh check"*) i=0; while ((i < 300000)); do i=$((i + 1)); done ;; esac\n')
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
        self.stub_ci('case "$*" in "gh check"*) exit 4 ;; esac\n')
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
                self.stub_ci('case "$*" in "rs lint-changed "*) exit 3 ;; "rs cross-lint-changed "*) exit 4 ;; esac\n')
                self.change("rs/moq-net/src/lib.rs")
                self.change("kt/Example.kt")
                result = subprocess.run(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=dict(self.env, CHECK_JOBS=jobs),
                    text=True,
                    capture_output=True,
                )
                # The lane reports its first failure.
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertIn("ci: check rs failed", result.stderr)
                self.assertIn("ci: check rs_cross failed", result.stderr)
                calls = (self.root / "calls").read_text().splitlines()
                self.assertIn("kt check", calls)
                # A failed phase skips the rest of its own module.
                self.assertFalse(any(call.startswith("rs test-changed ") for call in calls), calls)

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
            return {
                " ".join(call.split(" ")[:2]) for call in (calls.read_text() if calls.exists() else "").splitlines()
            } & rust_all

        rust_local = {"rs lint-changed", "rs test-changed", "rs lint-targets-changed"}
        rust_all = rust_local | {
            "rs doc-changed",
            "rs cross-lint-changed",
            "rs send-depth-changed",
        }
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
        # Neither new paths nor content edits outside the phase count.
        self.change("js/net/src/index.ts")
        self.assertEqual(run(), set())
        self.change("js/net/src/index.ts")
        self.assertEqual(run(), set())
        # Unrelated env vars still invalidate the memo.
        self.assertEqual(run(RUSTFLAGS="-Dwarnings"), rust_local)
        self.assertEqual(run(RUSTFLAGS="-Dwarnings"), set())
        self.assertEqual(run(RUSTFLAGS="-Dwarnings", UNFORESEEN="1"), rust_local)
        self.change("rs/dep/src/lib.rs")
        self.assertEqual(run(), rust_local)
        self.assertEqual(run(CHECK_RERUN="1"), rust_local)
        # Only the lint reads CI_STRICT for this selection.
        shared = {"rs test-changed", "rs lint-targets-changed"}
        self.assertEqual(run("ci", CI_STRICT="1", NEXTEST_PROFILE="ci"), rust_all - shared)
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
        self.assertEqual(run(), rust_local - {"rs lint-targets-changed"})

    def test_empty_snapshot_filters_and_grep_errors(self):
        self.change("quest/only.md")
        # Run the real snapshot against a filter that matches nothing, then only quests.
        script = (self.repo / "sh/dispatch.sh").read_text()
        snapshot = re.search(r"^snapshot_for\(\) \(.*?^\)$", script, re.M | re.S)[0]
        command = f'set -eo pipefail\nlogs=$2\n{snapshot}\nsnapshot_for "$1"'
        empty = self.git("hash-object", "-t", "tree", os.devnull)
        for pattern in ("^absent/", "^quest/", "["):
            with self.subTest(pattern=pattern):
                result = subprocess.run(
                    ["bash", "-c", command, "_", pattern, self.root],
                    cwd=self.repo,
                    env=self.env,
                    capture_output=True,
                    text=True,
                )
                if pattern == "[":
                    self.assertNotEqual(result.returncode, 0)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout.strip(), empty)

    def test_rust_memos_follow_their_own_inputs(self):
        self.env.pop("CI_STRICT")
        self.env["CHECK_MODULES"] = "rs rs_lint_targets rs_doc rs_cross rs_send_depth rs_snippets rs_minimal"

        def run(strict=True):
            self.stub_ci()
            result = subprocess.run(
                ["bash", "sh/dispatch.sh", "ci" if strict else "check", "origin/main"],
                cwd=self.repo,
                env=dict(self.env, CI_STRICT="1") if strict else self.env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return set(re.findall(r"^==> (.+)$", result.stdout, re.M)) - set(
                re.findall(r"(?:ci|check): (.+) passed on these same inputs", result.stdout)
            )

        self.change("rs/dep/src/lib.rs")
        self.change("doc/guide.md")
        phases = {"check " + name for name in self.env["CHECK_MODULES"].split()} | {"test rs"}
        self.assertEqual(run(False), phases)
        self.assertEqual(run(), {"check rs"})
        self.change("js/net/src/index.ts")
        self.assertEqual(run(), set())
        (self.repo / "doc/guide.md").write_text("```rust\nbroken();\n```\n")
        self.assertEqual(run(), {"check rs_snippets"})
        self.change("sh/rs/reads.sh")
        self.assertEqual(run(), phases)
        self.git("add", ".")
        (self.repo / "sh/rs/reads.sh").unlink()
        self.assertEqual(run(), phases)
        # An unstaged swap between a file and a directory still counts.
        swapped = self.repo / "rs/dep/src/swapped"
        self.change("rs/dep/src/swapped")
        self.git("add", ".")
        swapped.unlink()
        self.change("rs/dep/src/swapped/inner.rs")
        self.assertEqual(run(), phases)
        self.git("add", ".")
        shutil.rmtree(swapped)
        self.change("rs/dep/src/swapped")
        self.assertEqual(run(), phases)
        self.assertEqual(run(), set())
        # So does an edit in the second the index was written, with the size unchanged.
        source, staged = self.repo / "rs/dep/src/lib.rs", 1_700_000_000
        self.git("config", "core.trustctime", "false")
        os.utime(source, (staged, staged))
        self.git("add", ".")
        os.utime(self.repo / ".git/index", (staged, staged))
        self.assertEqual(run(), set())
        source.write_text("x" * source.stat().st_size)
        os.utime(source, (staged, staged))
        self.assertEqual(run(), phases)
        self.change("flake.nix")
        self.assertEqual(run(), {"check rs", "check rs_cross", "check rs_send_depth"})
        self.change("sh/checks.sh")
        self.assertEqual(run(), {"check rs"})
        # moq-uring needs strict mode, but its Bun tests are opt-in.
        self.change("rs/moq-uring/tests/identity.rs")
        self.assertEqual(run(False), phases)
        self.assertEqual(run(), {"check rs", "test rs"})
        self.change("js/net/src/index.ts")
        self.assertEqual(run(), set())

    def test_strict_modules_skip_local_check_unless_named_or_strict(self):
        self.stub_ci()
        self.change("rs/dep/src/lib.rs")
        env = dict(self.env)
        env.pop("CI_STRICT")
        (self.repo / "version.json").write_text('{"phase":"additive"}')
        # Local `just check` skips the strict-only modules.
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "check", "origin/main"], cwd=self.repo, env=env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = (self.root / "calls").read_text().splitlines()
        strict = ("rs cross-lint-changed ", "rs send-depth-changed ", "rs minimal ", "api-diff ")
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

    def command(self, pid):
        args = ["ps", "-o", "args=", "-p", pid.read_text().strip() or "0"]
        return subprocess.run(args, text=True, capture_output=True).stdout.strip()

    def test_terminating_the_run_stops_the_running_phase(self):
        pid = self.root / "pid"
        self.stub_ci(f'''case "$*" in
    "rs lint-changed "*) echo "waiting for a lock"; echo $$ >"{pid}"; exec sleep 600 ;;
esac
''')
        self.change("rs/kio/src/clock/mod.rs")
        for jobs in ("1", "3"):
            with self.subTest(jobs=jobs):
                pid.unlink(missing_ok=True)
                run = subprocess.Popen(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=dict(self.env, CHECK_JOBS=jobs),
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                )
                # The process tree below must show the stub's sleep, so wait for that
                # exec, or fail once the run ends without reaching it.
                deadline = time.monotonic() + 60
                while not pid.exists() or self.command(pid) != "sleep 600":
                    self.assertIsNone(run.poll(), "the run ended before its phase started")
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
        script = (self.repo / "sh/dispatch.d/rust.sh").read_text().splitlines()
        line = next(n for n, text in enumerate(script, 1) if text.startswith("check_rs()"))
        hook = self.root / "hook.sh"
        hook.write_text(f"""exec 9>/dev/null
BASH_XTRACEFD=9
declare -A hook=([rust.sh:{line}]=1)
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

    def test_api_diff_follows_phase_and_resolved_base(self):
        version = self.repo / "version.json"
        self.change("rs/dep/src/lib.rs")
        self.assertFalse(any(call.startswith("api-diff ") for call in self.run_ci()))
        version.write_text('{"phase":"breaking"}')
        self.assertFalse(any(call.startswith("api-diff ") for call in self.run_ci()))
        version.write_text('{"phase":"additive"}')
        for base in ("--all", "origin/release"):
            self.assertFalse(any(call.startswith("api-diff ") for call in self.run_ci(base)))
        self.env["GITHUB_BASE_REF"] = "release"
        self.assertFalse(any(call.startswith("api-diff ") for call in self.run_ci("")))
        # An explicit queue base wins. Widening other checks after a root
        # orchestration edit still leaves the API diff scoped to that commit.
        self.change("justfile")
        sha = self.git("rev-parse", "HEAD")
        calls = self.run_ci(
            sha, just='if [[ $1 == api-diff ]]; then [[ $CARGO_TARGET_DIR == "$PWD/target/api-diff-build" ]]; fi'
        )
        self.assertEqual([c for c in calls if c.startswith("api-diff ")], [f"api-diff --deny --changed={sha}"])

    def rust_ci(self, just="", extra="rs_cross rs_send_depth", **env):
        """Runs ci over every Rust module."""
        self.change("rs/dep/src/inner.rs")
        (self.repo / "version.json").write_text('{"phase":"additive"}')
        self.env.update(env, CHECK_MODULES=f"rs {extra} api_diff")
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
                "api-diff --deny",
            ],
        )

    def test_serial_rust_reuses_the_callers_target(self):
        calls = self.rust_ci(
            "if [[ $1 == rs ]]; then [[ $CARGO_TARGET_DIR == shared ]] || exit 1; fi",
            extra="rs_doc rs_lint_targets",
            CARGO_TARGET_DIR="shared",
        )
        self.assertIn("rs doc-changed", calls)
        self.assertIn("rs lint-targets-changed", calls)

    def test_parallel_rust_gives_each_target_directory_a_lane(self):
        self.env["CHECK_PARALLEL_RUST"] = "1"
        (self.repo / "target").symlink_to(self.root / "evicted")
        self.assert_parallel_rust(CHECK_JOBS="6")
        self.assert_parallel_rust(CHECK_JOBS="6", extra="rs_doc rs_lint_targets")

    def test_actions_keeps_stable_rust_targets(self):
        self.rust_ci(
            """case "$2" in
    doc-changed) [[ $CARGO_TARGET_DIR == "$PWD/target/check-doc" ]] || exit 1 ;;
    lint-targets-changed) [[ $CARGO_TARGET_DIR == "$PWD/target/check-lint-targets" ]] || exit 1 ;;
esac""",
            extra="rs_doc rs_lint_targets",
            GITHUB_ACTIONS="true",
        )

    def test_a_host_the_size_of_the_queue_runner_runs_rust_lanes_in_parallel(self):
        self.cpus(64)
        self.assert_parallel_rust(CHECK_DEDICATED_HOST="1")

    def assert_parallel_rust(self, **env):
        # The first recipe of each lane waits for the others' to start, so a serial run hangs here
        # until the wait gives up.
        started = self.root / ("started-" + env.get("extra", "default"))
        started.mkdir()
        calls = self.rust_ci(
            f"""case "$2" in
    doc-changed) [[ $CARGO_TARGET_DIR == "$PWD/target/check-doc."* ]] || exit 1 ;;
    lint-targets-changed) [[ $CARGO_TARGET_DIR == "$PWD/target/check-lint-targets."* ]] || exit 1 ;;
esac
case "$*" in
    "rs test-changed "*) ;;
    *)
        : >"{started}/$1-${{2%% *}}"
        for _ in $(seq 600); do
            set -- "{started}"/*
            [ "$#" -lt 4 ] || break
            sleep 0.05
        done
        [ "$#" -eq 4 ] ;;
esac
""",
            **env,
        )
        self.assertEqual(len(calls), 5, calls)
        self.assertFalse(list(self.repo.glob("target/check-*")))
        self.assertLess(calls.index("rs lint-changed"), calls.index("rs test-changed"))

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
        self.commit_base("doc/a.md", "doc/b.md", "c.toml", "d.nix", "e.json", "f.ts", "g.yml", "js/common/x.allow")
        for path in ("doc/a.md", "c.toml", "d.nix", "e.json", "js/common/x.allow"):
            self.change(path)
        calls = self.run_lints()
        self.assertIn("rumdl check --quiet -- doc/a.md", calls)
        self.assertIn("taplo format --check c.toml", calls)
        self.assertIn("nixfmt --check d.nix", calls)
        # Biome reads data one file at a time, and finds nothing to check in Markdown.
        self.assertIn("just biome e.json js/common/x.allow", calls)
        # Any file can be an extensionless script; shell.sh asks shfmt which are.
        self.assertIn("shell.sh check c.toml d.nix doc/a.md e.json js/common/x.allow", calls)
        self.assertFalse(any(call.startswith("just --fmt") for call in calls), calls)

    def test_a_lint_checks_every_file_when_its_config_or_pin_changes(self):
        self.commit_base("doc/a.md", "doc/b.md", "c.toml", "d.nix", "e.json", "f.ts")
        for path, expected in (
            (".rumdl.toml", ["rumdl check --quiet -- doc/a.md doc/b.md"]),
            ("flake.lock", ["rumdl check --quiet -- doc/a.md doc/b.md", "nixfmt --check d.nix"]),
            # Local source changes stay on the changed-file fast path.
            ("f.ts", ["just biome f.ts"]),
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

    def test_strict_biome_checks_the_diff_until_config_or_gate(self):
        self.commit_base("edited.ts", "untouched.ts", "biome.jsonc")
        self.change("edited.ts")
        self.env["NEXTEST_PROFILE"] = "ci"
        for github in ("", "true"):
            with self.subTest(github=github):
                self.env["GITHUB_ACTIONS"] = github
                self.assertIn("just biome edited.ts", self.run_lints())
                self.change("biome.jsonc")
                self.assertIn("just biome", self.run_lints())
                self.git("checkout", "--", "biome.jsonc")
                self.assertIn("just biome", self.run_lints("--all"))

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

    def test_full_gate_keeps_every_deferred_check(self):
        self.env["GITHUB_ACTIONS"] = "true"
        for modules in ("", "-proofs"):
            with self.subTest(modules=modules):
                self.env["CHECK_MODULES"] = modules
                calls = self.run_ci("--all")
                for recipe in ("rattle-rust miri", "js dead-code", "biome", "rs minimal --all"):
                    self.assertIn(recipe, calls)
                kani = {"kani_" + call.split()[-1].replace("-", "_") for call in calls if "just rs kani " in call}
                self.assertEqual(kani, set() if modules else KANI)

    def test_module_filter_splits_the_gate(self):
        modules = {
            "rs": ["rs lint-changed --all", "rs test-changed --all"],
            "-rs": ["rs doc-changed --all", "rs lint-targets-changed --all"],
        }
        for filter, expected in modules.items():
            with self.subTest(filter=filter):
                self.env["CHECK_MODULES"] = filter
                calls = self.run_ci("--all")
                # These modules run recipes of rs/justfile too.
                others = ("standalone-locks", "cross-lint-changed", "send-depth-changed", "minimal", "bans")
                rs = [
                    call
                    for call in calls
                    if call.startswith("rs ") and not call.startswith(tuple(f"rs {recipe}" for recipe in others))
                ]
                self.assertEqual(rs, expected)
                # Every other module runs in the job that does not name one.
                self.assertEqual("gh check" in calls, filter.startswith("-"))
        # The js tests run in a lane of their own, yet a filter naming js still covers them.
        for filter in ("js", "-js"):
            with self.subTest(filter=filter):
                self.env["CHECK_MODULES"] = filter
                calls = self.run_ci("--all")
                for task in ("js-check", "js-test"):
                    self.assertEqual(any(f"--only {task} " in call for call in calls), filter == "js", calls)
        self.env["CHECK_MODULES"] = "rs_shapes"
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "--all"], cwd=self.repo, env=self.env, text=True, capture_output=True
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("CHECK_MODULES names 'rs_shapes'", result.stderr)

    def test_each_path_selects_the_modules_that_read_it(self):
        # Each module's command, named by the module.
        watched = {
            "biome": "biome",
            "bans": "rs bans",
            "c": "c check",
            "cpp": "cpp check",
            "cross": "rs cross-lint-changed",
            "depth": "rs send-depth-changed",
            "flake": "nix flake check --print-build-logs",
            "go": "go check",
            "js_snippets": "js install frozen",
            "kt": "kt check",
            "locks": "rs standalone-locks --check",
            "py": "py check",
            "miri": "rattle-rust miri",
            "minimal": "rs minimal ",
            "dead_code": "js dead-code",
            "rust": "rs test-changed",
            "snippets": "python3 doc/lib/snippets/check.py rust",
            "swift": "swift check",
            "tooling": "pinned quest test --tag tooling",
        }
        for path, expected in (
            (".cargo/config", "cross depth flake rust snippets tooling"),
            (".cargo/config.toml", "c cpp cross depth flake go kt rust snippets swift tooling"),
            (".config/hakari.toml", "cross depth rust tooling"),
            (".github/workflows/queue.yml", "biome"),
            (".release-plz.toml", "tooling"),
            ("Cargo.lock", "cross depth flake locks rust tooling"),
            ("Cargo.toml", "cross depth flake locks rust snippets tooling"),
            ("README.md", "js_snippets snippets"),
            ("bench/compare.py", "tooling"),
            ("bun.lock", "biome tooling"),
            ("clippy.toml", "cross depth rust"),
            ("cpp/moq/FFI_SHA256.json", "biome cpp"),
            ("demo/justfile", "tooling"),
            ("deny.toml", "bans"),
            ("doc/lib/rs/index.md", "snippets"),
            ("doc/lib/samples.sh", "cpp cross depth go kt py rust swift"),
            ("doc/lib/snippets/rust.txt", "snippets"),
            ("flake.lock", "biome cross depth flake swift tooling"),
            ("flake.nix", "biome cross depth flake tooling"),
            ("go/wrapper/VERSION", "go tooling"),
            ("infra/example.nix", "flake"),
            ("js/common/no-double-cast.allow", "biome"),
            ("js/justfile", "tooling"),
            ("js/net/src/index.ts", "biome"),
            ("js/watch/src/video/decoder.ts", "biome"),
            ("kt/moq/build.gradle.kts", "kt"),
            ("new/workspace/Cargo.toml", "locks"),
            ("nix/overlay.nix", "flake tooling"),
            ("nix/runner/hog.py", "flake tooling"),
            ("package.json", "biome tooling"),
            ("packaging/moq-cli/nfpm.yaml", "biome tooling"),
            ("py/moq-ffi/README.md", "py"),
            ("py/moq-rs/moq/__init__.py", "py"),
            ("quest/m1/example.md", ""),
            ("rattle/kio/src/lib.rt", "rattle"),
            ("rs/dep/Cargo.toml", "cross depth flake locks rust tooling"),
            ("rs/dep/src/lib.rs", "cross depth rust"),
            ("rs/kio/macros/README.md", "cross depth rust snippets"),
            ("rs/libmoq/native-libs/linux.txt", "c cpp cross depth flake rust tooling"),
            # Only the active wrappers; the frozen go, kt, and swift wait for Nightly.
            ("rs/moq-ffi/src/lib.rs", "c cpp cross depth py rust"),
            ("rs/moq-gst/smoke.sh", "cross depth rust tooling"),
            ("rs/moq-net/README.md", "cross depth rust snippets"),
            ("rs/moq-net/src/session.rs", "cross depth rust"),
            ("rs/uniffi-bindgen/Cargo.toml", "cross depth flake locks py rust tooling"),
            ("rust-toolchain.toml", "cross depth flake rust snippets"),
            ("sh/build-ffi.sh", "c cpp go kt swift tooling"),
            ("sh/rs/select.sh", "cross depth rust tooling"),
            ("snek.toml", "rattle"),
            ("swift/Sources/Moq/Moq.swift", "swift"),
            ("test/interop/clients/cpp/client", "cpp"),
            ("test/interop/clients/go/client", "go"),
            ("test/interop/clients/python/client", "py"),
            ("test/interop/interop.sh", "tooling"),
            ("test/interop/scope.py", "tooling"),
            ("test/lib/harness.sh", "tooling"),
            ("test/smoke/runner.py", "tooling"),
        ):
            with self.subTest(path=path):
                existed = (self.repo / path).exists()
                self.change(path)
                self.stub_ci()
                python = self.bin / "python3"
                python.write_text(python.read_text() + 'echo "python3 $*" >>"$CALLS"\n')
                result = subprocess.run(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=self.env,
                    text=True,
                    capture_output=True,
                )
                if existed:
                    self.git("restore", "--", path)
                else:
                    (self.repo / path).unlink()
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = (self.root / "calls").read_text().splitlines()
                selected = {name for name, call in watched.items() if any(c.startswith(call) for c in calls)}
                if "rattle" in calls:  # Exact match, since rattle-rust miri is a separate module.
                    selected.add("rattle")
                self.assertEqual(selected, set(expected.split()))
                # The workflow lints gate every diff.
                self.assertTrue(any(call.startswith("gh check always") for call in calls), calls)

    def gh_checks(self, *paths, action="ci", **env):
        """The groups of sh/gh/check.txt a diff of these paths runs, or None when it runs no check."""
        for path in paths:
            self.change(path)
        self.stub_ci()
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", action, "origin/main"],
            cwd=self.repo,
            env=dict(self.env, **env),
            text=True,
            capture_output=True,
        )
        self.git("checkout", "--", ".")
        self.git("clean", "-fdq")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [call for call in (self.root / "calls").read_text().splitlines() if call.startswith("gh check")]
        self.assertLessEqual(len(calls), 1, calls)
        return calls[0].removeprefix("gh check").split() if calls else None

    def test_gh_check_runs_the_groups_a_diff_can_break(self):
        (self.repo / "sh/gh").mkdir()
        shutil.copy(ROOT / "sh/gh/check.txt", self.repo / "sh/gh/check.txt")
        self.commit_base()
        every = {"always", "workflows", "rust"}
        listed = [line.split(" ", 1) for line in (ROOT / "sh/gh/check.txt").read_text().splitlines() if line[0] != "#"]
        self.assertEqual({group for group, _ in listed}, every)
        # These read files across the tree, such as the quests test-inventory.allow names, so no diff skips them.
        for script in ("sh/version.py", "sh/swole-pin.py", "sh/rs/verify-registry.py", "sh/gh/test-inventory.py"):
            self.assertIn(["always", f"python3 {script}"], listed)
        for path, groups in (
            ("quest/m1/example.md", "always"),
            ("doc/concept/example.md", "always"),
            ("cpp/moq/FFI_VERSION", "always"),
            ("js/net/src/index.ts", "always"),
            (".github/workflows/alert.yml", "always workflows"),
            (".github/actions/nextest/action.yml", "always workflows"),
            (".github/zizmor.yml", "always workflows"),
            ("sh/gh/alert.ts", "always workflows"),
            # sh/rs/select.sh names these, and queue-nvidia-paths.test.ts runs it over every file.
            (".github/actions/rust-cache/action.yml", "always workflows rust"),
            (".github/workflows/queue.yml", "always workflows rust"),
            (".github/workflows/queue-build.yml", "always workflows rust"),
            (".github/workflows/queue-nvidia.yml", "always workflows rust"),
            ("sh/gh/queue-nvidia-paths.test.ts", "always workflows rust"),
            ("sh/jq.sh", "always workflows rust"),
            ("flake.nix", "always workflows rust"),
            ("bunfig.toml", "always workflows rust"),
            ("bun.lock", "always workflows rust"),
            ("rs/moq-net/src/lib.rs", "always rust"),
            ("rs/added/Cargo.toml", "always rust"),
            ("Cargo.lock", "always rust"),
            ("sh/rs/reads.sh", "always rust"),
            ("sh/workers.sh", ""),
            ("sh/dispatch.d/rust.sh", "always rust"),
            # Paths outside rs/ that Rust sources read.
            ("vectors/json/window-regressions.json", "always rust"),
            ("test/interop/added.ts", "always rust"),
            # An empty list runs every group: the list, its runner, and its selection changed.
            ("sh/gh/check.txt", ""),
            ("sh/gh/check.sh", ""),
            ("sh/dispatch.d/gh.sh", ""),
        ):
            with self.subTest(path=path):
                self.assertEqual(self.gh_checks(path), groups.split())
        self.assertEqual(self.gh_checks("quest/m1/example.md", "rs/moq-net/src/lib.rs"), ["always", "rust"])
        # Naming the module runs it whole.
        self.assertEqual(self.gh_checks("quest/m1/example.md", CHECK_MODULES="gh"), [])
        self.assertIn("gh check", self.run_ci("--all"))

    def test_a_local_check_runs_gh_check_only_for_its_own_files(self):
        self.env.pop("CI_STRICT")
        self.assertIsNone(self.gh_checks("rs/moq-net/src/lib.rs", action="check"))
        self.assertEqual(self.gh_checks("version.json", action="check"), ["always"])
        self.assertEqual(self.gh_checks(".github/workflows/alert.yml", action="check"), ["always", "workflows"])

    def rattle_workspace(self):
        for crate, deps in (("low", []), ("mid", ["low"]), ("alone", []), ("parity", ["mid"]), ("live_cases", ["low"])):
            manifest = self.repo / f"rattle/{crate}/snek.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(f"deps = {json.dumps(deps)}\n")
        for crate in ("cache", "route", "bridge", "ietf", "lite07", "lite08"):
            manifest = self.repo / f"rattle/{crate}_cases/snek.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text("deps = []\n")
        (self.repo / "rattle/moq_host").mkdir(parents=True)
        (self.repo / "rattle/moq_host/snek.toml").write_text("deps = []\n")
        support = self.repo / "rattle/test-support/Cargo.toml"
        support.parent.mkdir()
        support.write_text('[package]\nname = "rattle-test-support"\n')
        for crate in ("ietf_cases", "lite07_cases", "moq_host"):
            (self.repo / f"rattle/{crate}/Cargo.toml").write_text(
                '[dev-dependencies]\nrattle-test-support = { path = "../test-support" }\n'
            )
        (self.repo / "rattle/mid/ported.txt").write_text("0 rs/pinned.rs\n")
        self.commit_base("snek.toml", "rattle/README.md", "rs/pinned.rs")

    def test_rattle_rust_runs_both_profiles_and_only_reached_extras(self):
        self.rattle_workspace()
        self.stub_ci()
        cargo = self.bin / "cargo"
        cargo.write_text('#!/bin/sh\necho "$*" >>"$CALLS"\n')
        for crates, harnesses in (
            (["moq_host"], ["moq_host"]),
            (["mid"], ["parity"]),
            (["live_cases"], ["live_cases"]),
            (["low", "mid"], ["parity", "live_cases"]),
        ):
            with self.subTest(crates=crates):
                calls = self.root / "calls"
                calls.write_text("")
                subprocess.run(["bash", "sh/rattle-rust.sh", *crates], cwd=self.repo, env=self.env, check=True)
                commands = calls.read_text().splitlines()
                self.assertCountEqual(
                    [
                        (re.search(r"rattle/(\w+)/Cargo.toml", c)[1], "--release" in c)
                        for c in commands
                        if c.startswith("nextest run") and "--manifest-path" in c
                    ],
                    [(harness, release) for release in (False, True) for harness in harnesses],
                )
                self.assertEqual(any(c.startswith("bench ") for c in commands), "live_cases" in harnesses)
                self.assertEqual(any("-p kixel-net -p moq-net" in c for c in commands), "parity" in harnesses)

    def test_rattle_rust_passes_resolved_tools_to_cargo(self):
        self.rattle_workspace()
        self.stub_ci()
        snek = self.root / "actual snek"
        (self.bin / "snek").rename(snek)
        (self.bin / "snek").symlink_to(snek)
        checksum = self.bin / "sha256sum"
        checksum.symlink_to(snek)
        (self.bin / "cargo").write_text(
            '#!/bin/sh\necho "$RATTLE_HARNESS_SNEK|$RATTLE_HARNESS_GIT|$RATTLE_HARNESS_SHA256SUM" >>"$CALLS"\n'
        )
        subprocess.run(
            ["bash", "sh/rattle-rust.sh", "live_cases"],
            cwd=self.repo,
            env=dict(self.env, SNEK_ALLOW_MATERIALIZED="1"),
            check=True,
        )
        # Debug, release and bench must all get the same tools. Keep sha256sum's multicall name.
        tools = f"{snek.resolve()}|{(self.bin / 'git').resolve()}|{checksum}"
        self.assertEqual((self.root / "calls").read_text().splitlines(), [tools] * 3)

    def test_miri_replaces_the_stamp_atomically(self):
        self.stub_ci()
        (self.bin / "readlink").symlink_to(real_tool("readlink"))
        for path in ("flake.nix", "flake.lock"):
            self.change(path)
        (self.bin / "nix").write_text('#!/bin/sh\necho "$PWD/target/sysroot"\n')
        stamp = self.repo / "target/nix-rust-miri.stamp"
        stamp.parent.mkdir()
        stamp.write_text("previous")
        reader = self.root / "reader"
        reader.hardlink_to(stamp)
        subprocess.run(["bash", "sh/rattle-rust.sh", "miri"], cwd=self.repo, env=self.env, check=True)
        self.assertIn("target/sysroot", stamp.read_text())
        self.assertEqual(reader.read_text(), "previous")

    def test_rattle_rust_overlaps_profiles_and_collects_failures(self):
        self.rattle_workspace()
        self.stub_ci()
        # Neither of the first two builds can finish before the other starts.
        os.mkfifo(self.repo / "started")
        (self.bin / "cargo").write_text(
            """#!/bin/sh
echo "$CARGO_BUILD_JOBS $NEXTEST_TEST_THREADS" >>"$CALLS"
[ "$CARGO_BUILD_JOBS" = 3 ] || exit 5
case "$*" in
    *--release*cache_cases*) echo ready >started ;;
    *cache_cases*) read -r <started; exit 3 ;;
    *--release*route_cases*) exit 4 ;;
esac
"""
        )
        result = subprocess.run(
            ["bash", "sh/rattle-rust.sh", "cache_cases", "route_cases"],
            cwd=self.repo,
            env=dict(self.env, QUEST_WORKERS="6", CARGO_BUILD_JOBS="8", NEXTEST_TEST_THREADS="4"),
            text=True,
            capture_output=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("debug cache_cases", result.stderr)
        self.assertIn("release route_cases", result.stderr)
        self.assertEqual((self.root / "calls").read_text().splitlines(), ["3 2"] * 4)

    def test_rattle_rust_cancellation_prints_the_unfinished_job(self):
        self.rattle_workspace()
        self.stub_ci()
        os.mkfifo(self.repo / "started")
        os.mkfifo(self.repo / "blocked")
        (self.bin / "cargo").write_text(
            """#!/bin/sh
case "$*" in
    *--release*) read -r <started; kill -TERM "$runner" ;;
    *) echo 'unfinished test' >&2; echo ready >started; read -r <blocked ;;
esac
"""
        )
        result = subprocess.run(
            ["bash", "-c", "export runner=$$; exec bash sh/rattle-rust.sh cache_cases"],
            cwd=self.repo,
            env=dict(self.env, QUEST_WORKERS="2", CARGO_BUILD_JOBS="2", NEXTEST_TEST_THREADS="2"),
            text=True,
            capture_output=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 143, result.stderr)
        self.assertIn("debug cache_cases", result.stderr)
        self.assertIn("unfinished test", result.stderr)

    def test_rattle_rust_one_worker_still_runs_every_harness(self):
        self.rattle_workspace()
        self.stub_ci()
        (self.bin / "cargo").write_text(
            '#!/bin/sh\necho "$CARGO_BUILD_JOBS $NEXTEST_TEST_THREADS" >>"$CALLS"\nexit 3\n'
        )
        result = subprocess.run(
            ["bash", "sh/rattle-rust.sh", "cache_cases", "route_cases"],
            cwd=self.repo,
            env=dict(self.env, QUEST_WORKERS="1", CARGO_BUILD_JOBS="8", NEXTEST_TEST_THREADS="num-cpus"),
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual((self.root / "calls").read_text().splitlines(), ["1 1"] * 4)

    def test_rattle_runs_the_harnesses_a_diff_reaches(self):
        self.rattle_workspace()
        self.env["CHECK_MODULES"] = "rattle"
        for path, crates in (
            ("rattle/README.md", None),
            ("rattle/moq_host/tests/vectors.rs", "moq_host"),
            ("rattle/low/src/lib.rt", "low"),
            ("rattle/test-support/src/lib.rs", "ietf_cases lite07_cases moq_host"),
            ("snek.toml", ""),
            ("sh/rattle.sh", ""),
            ("sh/rattle-rust.sh", ""),
            ("rattle/Cargo.toml", ""),
            ("rattle/Cargo.lock", ""),
            ("rattle/harness-build/src/lib.rs", ""),
            ("rattle/harness-build/Cargo.toml", ""),
            ("rattle/mid/ported.txt", ""),
            ("rs/pinned.rs", ""),
            ("rs/moq-net/src/client.rs", ""),
            ("vectors/protocol/ietf.json", ""),
            ("--all", ""),
        ):
            with self.subTest(path=path):
                # A full-scope input must win even alongside a leaf edit.
                if crates == "":
                    self.change("rattle/moq_host/tests/vectors.rs")
                base = "--all" if path == "--all" else "origin/main"
                if path.endswith("/ported.txt"):
                    (self.repo / path).write_text("1 rs/pinned.rs\n")
                elif path != "--all":
                    self.change(path)
                local = self.run_ci(base)
                self.env["GITHUB_ACTIONS"] = "true"
                queue = self.run_ci(base)
                del self.env["GITHUB_ACTIONS"]
                self.git("reset", "--hard", "-q")
                self.git("clean", "-fdq")
                expected = ["rattle"]
                if crates is not None:
                    expected.append(f"rattle-rust {crates}".rstrip())
                for calls in (local, queue):
                    self.assertEqual([c for c in calls if c.startswith("rattle")], expected)
                self.assertEqual(any("--only rattle " in c for c in local), crates == "")

    def test_miri_runs_the_harnesses_a_diff_reaches(self):
        self.rattle_workspace()
        # moq_sh always has a call to record.
        self.change("infra/moq-sh/install.sh")
        self.env["CHECK_MODULES"] = "rattle_miri moq_sh"
        everything = ["parity", "live_cases"]
        everything += [f"{crate}_cases" for crate in ("cache", "route", "bridge", "ietf", "lite07", "lite08")]
        everything.append("moq_host")
        for path, crates, harnesses in (
            ("rattle/low/src/lib.rt", "low", ["parity", "live_cases"]),
            ("rattle/mid/src/lib.rt", "mid", ["parity"]),
            ("rattle/lite08_cases/tests/flows.rs", "lite08_cases", ["lite08_cases"]),
            ("rattle/alone/src/lib.rt", "alone", []),
            (
                "rattle/test-support/src/lib.rs",
                "ietf_cases lite07_cases moq_host",
                ["ietf_cases", "lite07_cases", "moq_host"],
            ),
            ("rattle/README.md", None, []),
            ("snek.toml", "", everything),
            ("sh/rattle-rust.sh", "", everything),
            ("sh/dispatch.d/rattle.sh", "", everything),
            ("rattle/Cargo.toml", "", everything),
            ("rattle/Cargo.lock", "", everything),
            ("rattle/harness-build/src/lib.rs", "", everything),
            ("rattle/harness-build/Cargo.toml", "", everything),
            ("flake.nix", "", everything),
            ("rs/moq-net/src/lib.rs", "", everything),
            ("vectors/protocol/lite08.json", "", everything),
            (".config/nextest.toml", "", everything),
        ):
            with self.subTest(path=path):
                existed = (self.repo / path).exists()
                before = (self.repo / path).read_bytes() if existed else b""
                (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
                (self.repo / path).write_bytes(before + b"\n# edited\n")
                # Locally each harness is a task, which quest runs or finds cached; the queue runs the recipe.
                local = [call for call in self.run_ci() if "quest test" in call]
                self.env["GITHUB_ACTIONS"] = "true"
                queue = [call for call in self.run_ci() if call.startswith("rattle-rust")]
                del self.env["GITHUB_ACTIONS"]
                if existed:
                    (self.repo / path).write_bytes(before)
                else:
                    (self.repo / path).unlink()
                tasks = [word for call in local for word in call.split() if word.startswith("rattle_miri_")]
                self.assertEqual(tasks, [f"rattle_miri_{harness}" for harness in harnesses])
                self.assertEqual(queue, [] if crates is None else [f"rattle-rust miri {crates}".rstrip()])
        # Another host skips every harness, in the dev shell and in the merge queue.
        self.change("snek.toml")
        for env in ({}, {"GITHUB_ACTIONS": "true"}):
            with self.subTest(ostype="darwin24", env=env):
                self.stub_ci()
                result = subprocess.run(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=dict(self.env, OSTYPE="darwin24", **env),
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("rattle_miri: skipping; Miri gates on Linux", result.stdout + result.stderr)
                self.assertNotRegex((self.root / "calls").read_text(), r"rattle-rust miri|rattle_miri_")

    def test_an_edit_to_ported_rust_selects_the_crate_that_pins_it(self):
        pins = self.repo / "rattle/kio/ported.txt"
        pins.parent.mkdir(parents=True)
        pins.write_text("0 rs/kio/src/wall.rs\n1 rs/kio/src/deadline.rs\n")
        self.commit_base(
            "rs/kio/src/wall.rs", "rs/kio/src/deadline.rs", "rs/kio/src/wall/test.rs", "rs/kio/src/wallXrs"
        )
        for path, selected in (
            ("rs/kio/src/wall.rs", True),
            ("rs/kio/src/deadline.rs", True),
            ("rs/kio/src/wall/test.rs", False),
            ("rs/kio/src/wallXrs", False),
        ):
            with self.subTest(path=path):
                self.change(path)
                self.assertEqual("rattle" in self.run_ci(), selected)
                self.git("checkout", "--", path)

    def proofs(self, **env):
        """The proof modules `just ci` ran over the working tree's diff, and its result."""
        times = self.root / "times"
        times.unlink(missing_ok=True)
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "ci", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, CHECK_TIMES=str(times), **env),
            text=True,
            capture_output=True,
        )
        return {line.split()[3] for line in times.read_text().splitlines()[:-1]} & PROOFS, result

    def test_a_diff_selects_the_proofs_whose_sources_it_reaches(self):
        verus = {name for name in PROOFS if name.startswith("verus_")}
        kio = {"verus_kio", "verus_moq_net"}
        net = {"verus_moq_net"}
        self.stub_ci()
        for path, expected in (
            (".cargo/config.toml", verus),
            ("Cargo.lock", verus),
            ("Cargo.toml", verus),
            ("doc/concept/index.md", set()),
            ("flake.lock", PROOFS - KANI),
            ("flake.nix", PROOFS - KANI),
            ("js/net/src/index.ts", set()),
            ("nix/kani.nix", KANI),
            ("nix/overlay.nix", set()),
            ("nix/route-proof.nix", {"agda"}),
            ("nix/verus.nix", verus),
            ("rs/hang/src/lib.rs", set()),
            ("rs/kio/CHANGELOG.md", set()),
            ("rs/kio/macros/src/lib.rs", kio),
            ("rs/kio/src/lib.rs", kio),
            ("rs/kio/verify/Cargo.lock", {"verus_kio"}),
            ("rs/kixel-net/src/path/mod.rs", net),
            ("rs/kixel-net/src/route/relay.rs", net | {"agda"}),
            ("rs/kixel-net/verify/route-algebra/Route.agda", {"kani_kixel_net", "agda"}),
            ("rs/kongest/src/lib.rs", {"verus_kongest"}),
            ("rs/kuic-sock/src/lib.rs", set()),
            ("rs/kuic/src/lib.rs", set()),
            ("rs/manual.just", KANI | verus),
            ("rs/moq-auth/verify/path.rs", {"kani_moq_auth"}),
            ("rs/moq-net/src/lib.rs", net),
            ("rs/moq-net/verify-verus/Cargo.toml", {"kani_moq_net", "verus_moq_net"}),
            ("rs/moq-relay/src/cache/budget.rs", {"verus_moq_relay"}),
            ("rs/moq-uring/build.rs", set()),
            ("rust-toolchain.toml", verus),
        ):
            with self.subTest(path=path):
                self.change(path)
                ran, result = self.proofs()
                (self.repo / path).unlink()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(ran, expected)

    def test_each_kani_proof_file_selects_only_its_crate(self):
        self.stub_ci()
        paths = subprocess.check_output(
            ["git", "grep", "-lF", "-e", "kani::proof", "-e", "cfg(kani)", "--", "rs/*"],
            cwd=ROOT,
            text=True,
        ).splitlines()
        seen = set()
        for path in paths:
            task = "kani_" + path.split("/")[1].replace("-", "_")
            if task not in KANI:
                continue
            with self.subTest(path=path):
                seen.add(task)
                self.change(path)
                shutil.copyfile(ROOT / path, self.repo / path)
                ran, result = self.proofs()
                (self.repo / path).unlink()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(ran & KANI, {task})
        self.assertEqual(seen, KANI)

    def test_kani_proof_module_with_a_platform_guard(self):
        self.stub_ci()
        path = "rs/kuic-sock/src/udp/cmsg/mod.rs"
        self.change(path)
        for guard, expected in (
            ('cfg(all(kani, target_os = "linux"))', {"kani_kuic_sock"}),
            ('cfg(all(target_os = "linux", kani))', {"kani_kuic_sock"}),
            ('cfg(all(target_os = "linux", test))', set()),
            ("cfg_attr(kani, derive(Clone))", {"kani_kuic_sock"}),
            ("cfg_attr(not_kani, derive(Clone))", set()),
        ):
            with self.subTest(guard=guard):
                (self.repo / path).write_text(f"#[{guard}]\nmod proof;\n")
                ran, result = self.proofs()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(ran, expected)

    def test_removing_the_last_kani_marker_still_selects_the_proof(self):
        path = "rs/kuic/src/example.rs"
        self.change(path)
        source = self.repo / path
        source.write_text("#[kani::proof]\nfn check() {}\n")
        self.commit_base()
        self.stub_ci()
        source.write_text("fn check() {}\n")
        self.assertEqual(self.proofs()[0], {"kani_kuic"})
        source.unlink()
        self.assertEqual(self.proofs(GITHUB_ACTIONS="true")[0], {"kani_kuic"})

    def test_a_failed_proof_fails_ci_and_check_leaves_proofs_out(self):
        self.stub_ci('[[ "$*" != "test route-proof" ]] || exit 4\n')
        nix = self.bin / "nix"
        nix.write_text(nix.read_text() + '[[ "$*" != *" just rs "* ]] || exit 4\n')
        self.change("rs/kixel-net/verify/route-algebra/Route.agda")
        self.change("rs/moq-relay/verify/Cargo.toml")
        # Through the cached tasks in the dev shell, and directly in the merge queue.
        for env in ({}, {"GITHUB_ACTIONS": "true"}):
            with self.subTest(env=env):
                ran, result = self.proofs(**env)
                self.assertEqual(result.returncode, 4, result.stderr)
                self.assertEqual(ran, {"kani_kixel_net", "verus_moq_relay", "agda"})
                for name in ran:
                    self.assertRegex(result.stderr + result.stdout, rf"check {name} failed")
        calls = (self.root / "calls").read_text()
        self.assertIn("nix develop .#kani --command just rs kani kixel-net\n", calls)
        self.assertIn("nix develop .#verus --command just rs verify moq-relay\n", calls)
        # The proof shells exist only on Linux, so another host skips them rather than failing.
        for env in ({}, {"GITHUB_ACTIONS": "true"}):
            with self.subTest(ostype="darwin24", env=env):
                (self.root / "calls").write_text("")
                ran, result = self.proofs(OSTYPE="darwin24", **env)
                self.assertEqual(result.returncode, 0, result.stderr)
                for name in ("kani_kixel_net", "verus_moq_relay", "agda"):
                    self.assertIn(f"skipping {name}; its proof shell is Linux only", result.stdout + result.stderr)
                calls = (self.root / "calls").read_text()
                self.assertRegex(calls, r"(?m)^gh check( always|$)")
                self.assertNotRegex(calls, rf"just rs (kani|verify) |route-proof|\b({'|'.join(sorted(PROOFS))})\b")
        # The hosted release gate leaves them out by one name.
        ran, result = self.proofs(CHECK_MODULES="-proofs")
        self.assertEqual((ran, result.returncode), (set(), 0), result.stderr)
        ran, _ = self.proofs(CHECK_MODULES="proofs")
        self.assertEqual(ran, {"kani_kixel_net", "verus_moq_relay", "agda"})
        # `just fix` has no proofs to name, which must not widen to every fixer.
        result = subprocess.run(
            ["bash", "sh/dispatch.sh", "fix", "origin/main"],
            cwd=self.repo,
            env=dict(self.env, CHECK_MODULES="proofs"),
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        # `just check` leaves them to `just ci`.
        self.env.pop("CI_STRICT")
        ran, result = self.proofs()
        self.assertEqual((ran, result.returncode), (set(), 0), result.stderr)

    def test_a_domain_file_selects_only_the_modules_it_registers(self):
        # The modules whose scope is a diff's own paths, beyond those every diff runs or sh/ selects.
        every = {"api_diff", "gh", "shell", "large_files", "text", "tooling"}
        files = sorted((ROOT / "sh/dispatch.d").glob("*.sh"))
        self.assertEqual(
            {file.name for file in files},
            {"rust.sh", "proofs.sh", "ffi.sh", "js.sh", "rattle.sh", "nix.sh", "gh.sh", "docs.sh", "lint.sh"},
        )
        for file in files:
            with self.subTest(file=file.name):
                registered = set(re.findall(r"^module (\w+)", file.read_text(), re.M))
                registered |= PROOFS if file.name == "proofs.sh" else set()
                self.assertTrue(registered)
                path = f"sh/dispatch.d/{file.name}"
                self.change(path)
                self.stub_ci()
                times = self.root / "times"
                result = subprocess.run(
                    ["bash", "sh/dispatch.sh", "ci", "origin/main"],
                    cwd=self.repo,
                    env=dict(self.env, CHECK_TIMES=str(times)),
                    text=True,
                    capture_output=True,
                )
                self.git("checkout", "--", path)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn("running everything", result.stderr)
                ran = {line.split()[3] for line in times.read_text().splitlines()[:-1]}
                self.assertEqual(ran, (registered - FULL_GATE - KANI) | every)
                calls = (self.root / "calls").read_text()
                self.assertNotIn("--all", calls)
        # A widened PR run still leaves the full-gate modules to --all.
        self.change("sh/dispatch.sh")
        self.env["GITHUB_ACTIONS"] = "true"
        calls = self.run_ci()
        self.assertIn("rs lint-changed --all", calls)
        self.assertNotIn("rs minimal --all", calls)
        self.assertNotIn("rattle-rust miri", calls)
        self.assertNotIn("js dead-code", calls)
        self.assertFalse(any("just rs kani " in call for call in calls))

    def test_a_narrow_flake_bump_selects_only_the_modules_reading_it(self):
        lock = json.loads((ROOT / "flake.lock").read_text())
        (self.repo / "flake.lock").write_text(json.dumps(lock))
        self.commit_base()
        # Lock node names shift as inputs nest; nixpkgs is a follows path, not a node.
        root = lock["nodes"]["root"]["inputs"]
        names = {name: root[name] for name in ("quest", "swole", "rattle2")}
        names["nixpkgs"] = lock["nodes"][root["quest"]]["inputs"]["nixpkgs"]
        for nodes in (("quest",), ("swole",), ("rattle2",), ("nixpkgs",), ("rattle2", "nixpkgs")):
            with self.subTest(nodes=nodes):
                bumped = json.loads(json.dumps(lock))
                for node in nodes:
                    bumped["nodes"][names[node]]["locked"]["rev"] = "0" * 40
                (self.repo / "flake.lock").write_text(json.dumps(bumped))
                calls = self.run_ci()
                # The proof shells build from nixpkgs, which no module narrows to.
                self.assertEqual(self.proofs()[0], PROOFS - KANI if "nixpkgs" in nodes else set())
                (self.repo / "flake.lock").write_text(json.dumps(lock))
                rs_cross = any(call.startswith("rs cross-lint-changed ") for call in calls)
                js = any(call.startswith("js ") or " --only js-" in call for call in calls)
                self.assertEqual(rs_cross, "nixpkgs" in nodes, calls)
                self.assertEqual(js, "nixpkgs" in nodes, calls)
                self.assertEqual("rattle" in calls, "rattle2" in nodes, calls)
                self.assertEqual("pinned quest check" in calls, nodes not in (("swole",), ("rattle2",)), calls)
                self.assertEqual("nix flake check --print-build-logs" in calls, nodes != ("quest",), calls)
                self.assertEqual(
                    any(call.startswith("pinned quest test --tag tooling ") for call in calls),
                    "nixpkgs" in nodes,
                    calls,
                )
        # A bump that also moves the nixpkgs moq follows from quest is a nixpkgs bump.
        bumped = json.loads(json.dumps(lock))
        for node in ("quest", "nixpkgs"):
            bumped["nodes"][names[node]]["locked"]["rev"] = "0" * 40
        (self.repo / "flake.lock").write_text(json.dumps(bumped))
        self.assertTrue(any(call.startswith("rs cross-lint-changed ") for call in self.run_ci()))


if __name__ == "__main__":
    parallel_tests.main(sys.modules[__name__])
