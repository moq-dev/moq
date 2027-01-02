"""Verify Rust selection and test target boundaries."""

import functools
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import parallel_tests

ROOT = Path(__file__).resolve().parents[2]
DEVICE_FEATURES = (
    "moq-video/capture moq-video/openh264 moq-audio/capture moq-audio/playback "
    "moq-audio/filter moq-cli/capture moq-cli/transcode moq-cli/openh264"
)


def live(test):
    """Marks a test that a Rust-only diff can break; see SelectTest."""
    test.live = True
    return test


def once(function):
    """Runs the function once for every test, whichever thread asks first."""
    lock, cached = threading.Lock(), functools.cache(function)

    @functools.wraps(function)
    def call():
        with lock:
            return cached()

    return call


@once
def cargo_metadata():
    return subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"], cwd=ROOT, text=True
    )


@once
def reads():
    return subprocess.check_output(["bash", "sh/rs/reads.sh"], cwd=ROOT, text=True)


@once
def snapshot():
    """A PATH directory whose `cargo metadata` and `bash sh/rs/reads.sh` print this checkout's answers
    from one real run, since sh/rs/select.sh asks for both every time. Anything else runs the real tool."""
    directory = tempfile.TemporaryDirectory()
    root = Path(directory.name)
    # A Cargo shim, such as mbx's, looks for the next cargo on PATH and would find this one.
    outside = f"PATH='{os.environ['PATH']}' "
    for tool, command, text, path in (
        ("cargo", "metadata --locked --format-version 1 --no-deps", cargo_metadata(), outside),
        ("bash", "sh/rs/reads.sh", reads(), ""),
    ):
        (root / f"{tool}.out").write_text(text)
        stub = root / tool
        stub.write_text(
            f'#!/bin/sh\n[ "$*" != "{command}" ] || exec cat "{root}/{tool}.out"\n'
            f'{path}exec "{shutil.which(tool)}" "$@"\n'
        )
        stub.chmod(0o755)
    # The caller holds the directory, which goes with the process.
    return directory


def target_features(which="tests"):
    """Every `required-features` of workspace targets matching `which` (`tests` or `benches-examples`)."""
    metadata = json.loads(cargo_metadata())
    return sorted(
        {
            f"{package['name']}/{feature}"
            for package in metadata["packages"]
            for target in package["targets"]
            if (target["test"] if which == "tests" else bool({"bench", "example"} & set(target["kind"])))
            for feature in target.get("required-features", [])
        }
    )


@once
def dispatch_scope():
    """The rs module's impact pattern, as sh/dispatch.d/rust.sh registers it."""
    return re.search(r"^module rs '([^']*)'", (ROOT / "sh/dispatch.d/rust.sh").read_text(), re.M).group(1)


def rust_reads():
    """Each `(crate directory, glob, file:line)` a Rust source reads outside its crate, from sh/rs/reads.sh."""
    return [tuple(line.split(" ", 2)) for line in reads().splitlines()]


def read_probes(glob):
    """Paths a read covers: the file it names, or a new file in each place a wildcard or directory leaves open."""
    if "*" not in glob:
        return [f"{glob}/added" if (ROOT / glob).is_dir() else glob]
    return [glob.replace("**/", nested).replace("**", "added").replace("*", "added") for nested in ("", "added/")]


def tested(call):
    """The crates a test call runs, by name: its nextest filter's packages, or else its `--package` ids."""
    names = re.findall(r"package\(=([^)]+)\)", call)
    # An id is `<url>#<name>@<version>`, or `<url>#<version>` for a directory named after its crate.
    ids = re.findall(r"--package (\S+)", call)
    return set(names) or {re.sub(r"^.*#([^@]+)@.*$|^.*/([^/#]+)#.*$", lambda m: m[1] or m[2], id) for id in ids}


def test_calls(calls, kuic_many=False):
    """The `rs test` calls among a selection's recipe calls, besides kuic's many-path rerun unless asked."""
    return [
        call
        for call in calls
        if call.startswith("rs test ") and (kuic_many or not call.endswith("package(=kuic) & kind(lib)"))
    ]


class SelectTest(unittest.TestCase):
    # A Rust-only diff skips this suite. A test that such a diff can break, because it
    # expects something of what the sources under rs/ read, name, or declare, is @live:
    # `just gh check` runs those, alone under --live, on every diff that touches Rust.

    def test_the_workspace_never_resolves_libfuzzer(self):
        # libFuzzer needs nightly and sanitizer flags, so the harness lives in fuzz/'s own
        # workspace and every `--workspace` build here stays on stable.
        lock = (ROOT / "Cargo.lock").read_text()
        self.assertIn('name = "moq-net"', lock)
        self.assertNotIn('name = "libfuzzer-sys"', lock)

    # CI runs target lints before its test build.
    def selected(
        self, *paths, action="lint", github_actions=False, strict=False, lock_seeds=None, capture_replay=False
    ):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            calls = scratch / "calls"
            just = scratch / "just"
            # One write per call: select.sh runs recipes concurrently, and a shell's printf can
            # split a long line across writes that another call's line lands between.
            just.write_text(
                "#!/usr/bin/env python3\n"
                "import os, sys\n"
                "fd = os.open(os.environ['SELECT_CALLS'], os.O_WRONLY | os.O_APPEND | os.O_CREAT)\n"
                "args = sys.argv[1:]\n"
                "if (\n"
                "    'cache_oracle::found_bugs_stay_fixed' in ' '.join(args)\n"
                "    or 'route_change::outage_tail_seed_36' in ' '.join(args)\n"
                ") and not os.getenv('SELECT_REPLAY'):\n"
                "    raise SystemExit\n"
                "if os.getenv('SELECT_SWEEP'):\n"
                "    args += [os.environ['KIO_SIM_SCHEDULE'], os.environ['KIO_SIM_PROBE']]\n"
                "os.write(fd, (' '.join(args) + '\\n').encode())\n"
            )
            just.chmod(0o755)
            if action == "minimal":
                # It runs Cargo itself, one crate at a time; `cargo metadata` stays real.
                cargo = scratch / "cargo"
                cargo.write_text(
                    '#!/bin/sh\n[ "$1" = check ] || { PATH=${PATH#*:}; exec cargo "$@"; }\n'
                    'echo "$CARGO_BUILD_WARNINGS $*" >>"$SELECT_CALLS"\n'
                    'case "$*" in *"${FAIL_CRATE:-none}"*) exit 1 ;; esac\n'
                )
                cargo.chmod(0o755)
            if lock_seeds is not None:
                # Stands in for the lockfile diff, which reads this checkout's own history.
                python = scratch / "python3"
                python.write_text(
                    f'#!/bin/sh\n[ "$1" != sh/rs/lock-seeds.py ] || {{ printf "%s" "$LOCK_SEEDS"; exit; }}\n'
                    f'exec {sys.executable} "$@"\n'
                )
                python.chmod(0o755)
            changed = scratch / "changed"
            changed.write_text("\n".join(paths) + "\n")
            env = dict(
                os.environ,
                LOCAL_SUPERVISED="1",
                PATH=f"{scratch}:{snapshot().name}:{os.environ['PATH']}",
                SELECT_CALLS=str(calls),
                BASH_ENV=os.devnull,
                GITHUB_ACTIONS=str(github_actions).lower(),
            )
            if action == "sweep":
                env["SELECT_SWEEP"] = "1"
            if capture_replay:
                env["SELECT_REPLAY"] = "1"
            env.pop("CI_STRICT", None)
            # Without a base, a lockfile change selects everything; sh/dispatch.sh exports one.
            env.pop("CHANGED_BASE", None)
            if lock_seeds is not None:
                env.update(CHANGED_BASE="HEAD", LOCK_SEEDS="".join(f"{seed}\n" for seed in lock_seeds))
            if strict:
                env["CI_STRICT"] = "1"
            # Exercise the same public recipe the isolated shard and full gate use.
            command = ["bash", "sh/rs/select.sh", action, str(changed)]
            if action == "minimal":
                command = [shutil.which("just"), "rs", "minimal", "--all" if paths == ("--all",) else str(changed)]
            subprocess.run(
                command,
                cwd=ROOT,
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
            return calls.read_text().splitlines() if calls.exists() else []

    def test_nextest_launcher_selects_workspace(self):
        features = [*DEVICE_FEATURES.split(), "moq-relay/_test"]
        features += [feature for feature in target_features("tests") if feature not in features]
        bench_features = sorted({feature.split("/", 1)[1] for feature in target_features("benches-examples")})
        for github_actions in (False, True):
            for action in ("check", "check-test", "lint", "test"):
                with self.subTest(action=action, github_actions=github_actions):
                    suffix = f" --features {' '.join(features)}" if action == "test" else ""
                    suffix += " --timings" if github_actions and action == "test" else ""
                    calls = self.selected("sh/rs/nextest.sh", action=action, github_actions=github_actions)
                    self.assertIn(f"rs {action} --workspace{suffix}", calls)
                    if action == "lint":
                        self.assertFalse(any(call.startswith("rs lint-targets ") for call in calls))
                        calls = self.selected("sh/rs/nextest.sh", action="lint-targets", github_actions=github_actions)
                    if action in ("lint", "check-test"):
                        (lint_call,) = [call for call in calls if call.startswith("rs lint-targets ")]
                        self.assertNotIn("--benches", lint_call)
                        self.assertNotIn("--examples", lint_call)
                        self.assertIn("--bench ", lint_call)
                        self.assertIn("--example ", lint_call)
                        self.assertIn(f" --features {' '.join(bench_features)}", lint_call)
        selected = self.selected("sh/rs/nextest.sh")
        # The gate's lint runs no extra feature builds beyond bench/example linting.
        self.assertNotIn("rs capture", selected)

    def test_cargo_configuration_selects_workspace(self):
        for path in (".cargo/config.toml", ".cargo/config"):
            for action in ("lint", "test"):
                with self.subTest(path=path, action=action):
                    calls = self.selected(path, action=action)
                    self.assertTrue(any(call.split()[:3] == ["rs", action, "--workspace"] for call in calls), calls)

    def nvidia_scope(self, path, lock_seeds=None):
        """`sh/rs/select.sh nvidia` on a one-path diff, with the lockfile diff stubbed as in `selected`."""
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            changed = scratch / "changed"
            changed.write_text(path + "\n")
            env = dict(os.environ, PATH=f"{snapshot().name}:{os.environ['PATH']}")
            env.pop("CHANGED_BASE", None)
            if lock_seeds is not None:
                python = scratch / "python3"
                python.write_text(
                    f'#!/bin/sh\n[ "$1" != sh/rs/lock-seeds.py ] || {{ printf "%s" "$LOCK_SEEDS"; exit; }}\n'
                    f'exec {sys.executable} "$@"\n'
                )
                python.chmod(0o755)
                env.update(
                    PATH=f"{scratch}:{env['PATH']}",
                    CHANGED_BASE="HEAD",
                    LOCK_SEEDS="".join(f"{seed}\n" for seed in lock_seeds),
                )
            output = subprocess.check_output(
                ["bash", "sh/rs/select.sh", "nvidia", str(changed)], cwd=ROOT, env=env, text=True
            )
            return output.strip()

    def test_nvidia_scope_follows_the_test_crates_and_their_dependencies(self):
        for path, affected in (
            ("flake.lock", "true"),
            ("sh/rs/nvidia.sh", "true"),
            (".github/actions/rust-cache/action.yml", "true"),
            ("rs/moq-video/src/frame.rs", "true"),
            ("rs/moq-transcode/src/lib.rs", "true"),
            ("rs/moq-mux/src/lib.rs", "true"),
            ("rs/moq-cli/src/main.rs", "false"),
            ("doc/setup/dev.md", "false"),
        ):
            with self.subTest(path=path):
                self.assertEqual(self.nvidia_scope(path), affected)

    def test_nvidia_scope_follows_what_a_lockfile_change_reaches(self):
        for seeds, affected in (
            (["moq-mux"], "true"),
            (["moq-cli"], "false"),
            (["moq-relay"], "false"),
            # A lockfile change it cannot place, or no merge base, runs the suite.
            (["ALL"], "true"),
            (None, "true"),
        ):
            with self.subTest(seeds=seeds):
                self.assertEqual(self.nvidia_scope("Cargo.lock", lock_seeds=seeds), affected)

    def test_hakari_configuration_selects_workspace(self):
        # It shapes the workspace-hack every crate depends on, and the lint checks it.
        calls = self.selected(".config/hakari.toml")
        self.assertTrue(any(call.split()[:3] == ["rs", "lint", "--workspace"] for call in calls), calls)
        self.assertRegex(".config/hakari.toml", dispatch_scope())

    def test_only_the_gates_recipes_select_the_workspace(self):
        calls = self.selected("rs/justfile")
        self.assertTrue(any(call.split()[:3] == ["rs", "lint", "--workspace"] for call in calls), calls)
        for action in ("lint", "test", "cross", "send-depth"):
            with self.subTest(action=action):
                self.assertEqual(self.selected("rs/manual.just", action=action), [])
        # So the gate must reach no recipe there, by name or as a dependency.
        manual = set(re.findall(r"^([a-z][\w-]*)[^:\n]*:(?!=)", (ROOT / "rs/manual.just").read_text(), re.M))
        self.assertIn("kani", manual)
        for source in ("rs/justfile", "sh/rs/select.sh", "sh/dispatch.d/rust.sh", "rs/xtask/src/jobs.rs"):
            called = set(re.findall(r"\bjust rs(?: |::)([\w-]+)", (ROOT / source).read_text()))
            self.assertEqual(called & manual, set(), source)

    def test_workspace_clippy_configuration_selects_workspace(self):
        # The root clippy.toml is every crate's lint policy, alone or beside one crate's change.
        for paths in (("clippy.toml",), ("clippy.toml", "rs/moq-stats/src/lib.rs")):
            with self.subTest(paths=paths):
                calls = self.selected(*paths)
                self.assertTrue(any(call.split()[:3] == ["rs", "lint", "--workspace"] for call in calls), calls)
        scope = dispatch_scope()
        self.assertRegex("clippy.toml", scope)

    def test_gate_runs_no_feature_matrix(self):
        # `just rs features` owns the isolated feature builds, outside the gate.
        for path, action in (
            ("rs/kio/src/lib.rs", "check"),
            ("rs/moq-video/src/lib.rs", "check-test"),
            ("Cargo.lock", "lint"),
        ):
            with self.subTest(path=path, action=action):
                calls = self.selected(path, action=action)
                self.assertFalse(any(call.endswith("-features") or "feature-shapes" in call for call in calls), calls)

    def test_gate_proves_send_depth_for_spawned_tasks(self):
        # Changes to spawned tasks or their dependencies can deepen their Send proofs.
        script = (ROOT / "sh/rs/send-depth.sh").read_text()
        crates = re.search(r"^all=\((.*)\)$", script, re.M).group(1).split()
        proof = ["rs send-depth " + " ".join(crates)]
        for path in ("rs/moq-net/src/lib.rs", "rs/kio/src/lib.rs", "Cargo.lock"):
            with self.subTest(path=path):
                self.assertEqual(self.selected(path, action="send-depth"), proof)
        # Its script and the flake, which pins its nightly, prove every crate, and compile no other.
        for path in ("sh/rs/send-depth.sh", "flake.lock", "flake.nix"):
            with self.subTest(path=path):
                self.assertEqual(self.selected(path, action="send-depth"), proof)
                self.assertEqual(self.selected(path, strict=True), [])
        # Each crate the script proves follows its own changes, and none it does not reach.
        for crate in crates:
            with self.subTest(crate=crate):
                (call,) = self.selected(f"rs/{crate}/src/lib.rs", action="send-depth")
                self.assertIn(crate, call.split()[2:])
        self.assertEqual(self.selected("rs/moq-watch/src/lib.rs", action="send-depth"), ["rs send-depth moq-watch"])
        # moq-net-tests builds against moq-net without changing it, and its name only starts with moq-net's.
        for path in ("rs/moq-cli/src/main.rs", "rs/moq-net-tests/tests/integration/main.rs"):
            with self.subTest(path=path):
                self.assertEqual(self.selected(path, action="send-depth"), [])
        # Its own module runs it, so the gate compiles it once.
        for action in ("lint", "test"):
            calls = self.selected("rs/moq-net/src/lib.rs", action=action, strict=True)
            self.assertFalse(any(call.startswith("rs send-depth") for call in calls), calls)

    def test_gate_checks_each_library_alone_without_default_features(self):
        def checked(path):
            calls = self.selected(path, action="minimal", strict=True)
            # Alone, since Cargo unifies the features of the packages one command selects, and the
            # library again without its tests, whose dev-dependencies can turn features on.
            shape = r"^deny check --locked --package \S+ --no-default-features (--lib|--all-targets)$"
            for call in calls:
                self.assertRegex(call, shape)
            names = [name for call in calls if call.endswith(" --lib") for name in tested(call)]
            self.assertEqual(
                names, [name for call in calls if call.endswith(" --all-targets") for name in tested(call)]
            )
            self.assertEqual(len(names) * 2, len(calls), calls)
            return set(names)

        self.assertEqual(checked("rs/moq-webrtc/src/lib.rs") & {"moq-webrtc", "moq-hls"}, {"moq-webrtc"})
        everything = checked("--all")
        self.assertEqual(checked("rs/justfile"), everything)
        # Compare both passes with the full library inventory, including crates
        # outside the fixed list that Nightly also lints and documents.
        packages = json.loads(
            subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT)
        )["packages"]
        self.assertEqual(
            everything,
            {
                package["name"]
                for package in packages
                if package["features"]
                and package["name"] != "workspace-features"
                and any(set(target["kind"]) & {"lib", "rlib", "cdylib", "staticlib"} for target in package["targets"])
            },
        )
        shard = re.search(r"for crate in (.*); do", (ROOT / "rs/justfile").read_text()).group(1).split()
        self.assertIn("moq-hls", shard)
        self.assertLessEqual({*shard, "qmux", "moq-rtmp", "moq-tokio", "moq-webrtc"}, everything)
        # A binary, and a crate without features.
        self.assertFalse({"moq-cli", "workspace-hack", "workspace-features"} & everything)
        self.assertLess(checked("rs/moq-mux/src/lib.rs"), everything)
        self.assertIn("moq-hls", checked("rs/moq-mux/src/lib.rs"))
        # A test target reaches no dependent.
        self.assertEqual(checked("rs/moq-net/tests/send.rs"), {"moq-net"})

    def test_minimal_check_reports_every_crate_that_fails(self):
        with (
            mock.patch.dict(os.environ, FAIL_CRATE="moq-hls"),
            self.assertRaises(subprocess.CalledProcessError) as error,
        ):
            self.selected("rs/moq-hls/src/lib.rs", action="minimal", strict=True)
        self.assertIn("--no-default-features: moq-hls (--lib) moq-hls (--all-targets)\n", error.exception.stderr)

    def test_send_depth_refuses_a_crate_it_does_not_prove(self):
        result = subprocess.run(
            ["bash", "sh/rs/send-depth.sh", "moq-net", "moq-cli"], cwd=ROOT, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("usage: sh/rs/send-depth.sh", result.stderr)

    def send_depth(self, tmp, *crates, fail="", cpus=64, cargo_jobs=""):
        """Run sh/rs/send-depth.sh on stub tools: the result, and the `cargo check` and `nix` calls."""
        tmp = Path(tmp)
        calls = tmp / "calls"
        calls.write_text("")
        for path, body in (
            # `nix build --out-link LINK --print-out-paths ATTR`
            ("path/nix", f'echo nix >>"{calls}"; ln -sfn "{tmp}/sysroot" "$3"; echo "{tmp}/sysroot"'),
            ("path/mbx", "exit 0"),
            ("path/nproc", f"echo {cpus}"),
            ("path/getconf", f"echo {cpus}"),
            ("sysroot/bin/rustc", "exit 0"),
            (
                "sysroot/bin/cargo",
                f'[[ $1 == check ]] || exit 0; echo "$*" >>"{calls}"; echo "log $*"; '
                f'[[ -z "{fail}" || "$*" != *"{fail}"* ]]',
            ),
        ):
            path = tmp / path
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"#!/usr/bin/env bash\n{body}\n")
            path.chmod(0o755)
        result = subprocess.run(
            ["bash", "sh/rs/send-depth.sh", *crates],
            cwd=ROOT,
            env={
                **os.environ,
                "PATH": f"{tmp}/path:{os.environ['PATH']}",
                "CARGO_TARGET_DIR": f"{tmp}/target",
                "QUEST_WORKERS": "",
                "GITHUB_ACTIONS": "",
                "CHECK_DEDICATED_HOST": "",
                "CARGO_BUILD_JOBS": cargo_jobs,
            },
            capture_output=True,
            text=True,
        )
        lines = calls.read_text().splitlines()
        return result, [line for line in lines if line != "nix"], lines.count("nix")

    def test_send_depth_proves_each_feature_set_apart(self):
        # Cargo locks a target directory, so each lane has its own. Local runs use the shared eight-worker budget.
        for cpus, lanes, jobs in ((64, 2, 4), (16, 2, 4), (4, 1, 4), (1, 1, 1)):
            with self.subTest(cpus=cpus), tempfile.TemporaryDirectory() as tmp:
                result, checks, _ = self.send_depth(tmp, cpus=cpus)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = [re.search(r"-j (\d+) --target-dir (\S+) (.*)$", check).groups() for check in checks]
                self.assertEqual(
                    sorted(proof for _, _, proof in calls),
                    [
                        "-p moq-audio --lib --tests",
                        "-p moq-ffi --lib --tests",
                        "-p moq-hls --lib",
                        "-p moq-hls --lib --no-default-features",
                        "-p moq-net --lib --test send",
                        "-p moq-relay --lib",
                        "-p moq-tokio --lib",
                        "-p moq-watch --lib --tests",
                    ],
                )
                self.assertEqual({jobs for jobs, _, _ in calls}, {str(jobs)})
                self.assertLessEqual(len({directory for _, directory, _ in calls}), lanes)
                if lanes == len(calls):
                    self.assertEqual(len({directory for _, directory, _ in calls}), lanes)

    def test_send_depth_divides_an_explicit_cargo_budget_across_lanes(self):
        with tempfile.TemporaryDirectory() as tmp:
            result, checks, _ = self.send_depth(tmp, cpus=64, cargo_jobs="2")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual({re.search(r"-j (\d+)", check).group(1) for check in checks}, {"1"})
            self.assertEqual(len({re.search(r"--target-dir (\S+)", check).group(1) for check in checks}), 2)

    def test_send_depth_fails_when_one_proof_does(self):
        with tempfile.TemporaryDirectory() as tmp:
            result, checks, _ = self.send_depth(tmp, "moq-hls", "moq-tokio", fail="--no-default-features")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("send-depth failed: moq-hls-minimal\n", result.stderr)
        # The others still run, and every log prints.
        self.assertEqual(len(checks), 3)
        for check in checks:
            self.assertIn(f"log {check}", result.stdout)

    def test_send_depth_builds_its_nightly_only_when_the_pin_moves(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"

            def builds():
                result, _, count = self.send_depth(tmp, "moq-tokio")
                self.assertEqual(result.returncode, 0, result.stderr)
                return count

            self.assertEqual(builds(), 1)
            self.assertEqual(builds(), 0)
            # Another flake.nix or flake.lock.
            stamp = target / "nix-rust-nightly.stamp"
            stamp.write_text("0" + stamp.read_text())
            self.assertEqual(builds(), 1)
            # sh/rs/fuzz.sh moved the link to another toolchain.
            link = target / "nix-rust-nightly"
            shutil.copytree(Path(tmp) / "sysroot", Path(tmp) / "other")
            link.unlink()
            link.symlink_to(Path(tmp) / "other")
            self.assertEqual(builds(), 1)

    def test_gate_proves_kuic_frame_drop(self):
        # kuic and its dependencies can make its receive loop drop a decoded frame whole.
        for path in ("rs/kuic/src/frame.rs", "rs/kio/src/lib.rs", "Cargo.lock"):
            with self.subTest(path=path):
                self.assertNotIn("rs frame-drop", self.selected(path, strict=False))
                self.assertEqual(self.selected(path, strict=True).count("rs frame-drop"), 1)
        # The script that runs the proof selects kuic, so an edit to it is proved too.
        self.assertIn("rs frame-drop", self.selected("sh/rs/frame-drop.sh", strict=True))
        # Only the lint phase runs it, and only with kuic selected.
        self.assertNotIn("rs frame-drop", self.selected("rs/kuic/src/frame.rs", action="test", strict=True))
        self.assertNotIn("rs frame-drop", self.selected("rs/moq-auth/src/lib.rs", strict=True))
        # kuic-sock's name contains kuic's, but kuic does not depend on it.
        self.assertNotIn("rs frame-drop", self.selected("rs/kuic-sock/src/lib.rs", strict=True))

    def test_gate_compiles_c_callers_against_libmoq(self):
        # libmoq, the C callers' own inputs, and workspace-wide changes.
        for path in (
            "rs/libmoq/src/lib.rs",
            "rs/libmoq/build.rs",
            "rs/libmoq/c-tests/on-demand-free.c",
            "sh/rs/c-tests.sh",
            "doc/lib/c/index.md",
            "doc/lib/samples.sh",
            "Cargo.lock",
        ):
            with self.subTest(path=path):
                self.assertRegex(path, dispatch_scope())
                self.assertEqual(self.selected(path).count("rs c-tests --syntax"), 1)
        # Upstream crate edits cannot alter rs/libmoq/src (where cbindgen reads moq.h),
        # so they skip the extra libmoq header check while still testing libmoq.
        self.assertNotIn("rs c-tests --syntax", self.selected("rs/moq-net/src/lib.rs"))
        (call,) = test_calls(self.selected("rs/moq-net/src/lib.rs", action="test"))
        self.assertIn("libmoq", tested(call))
        # Only the lint phase runs it, and only when libmoq is seeded.
        self.assertNotIn("rs c-tests --syntax", self.selected("rs/libmoq/src/lib.rs", action="test"))
        self.assertNotIn("rs c-tests --syntax", self.selected("rs/moq-auth/src/lib.rs"))

    def test_isolated_feature_builds_run_nightly_not_in_the_gate(self):
        # Each recompiles moq-net or the media crates in a shape no other build shares.
        nightly = subprocess.run(
            ["just", "--show", "rs::features"], cwd=ROOT, check=True, capture_output=True, text=True
        ).stdout
        isolated = nightly.split("isolated)", 1)[1].split(";;", 1)[0]
        self.assertIn("run just rs minimal --all\n", isolated)
        recipes = ("net-fuzz", "media-defaults", "wasm")
        for recipe in recipes:
            self.assertIn(f"run just rs {recipe}\n", nightly)
        for path in ("rs/moq-net/src/lib.rs", "rs/moq-audio/src/lib.rs", "Cargo.lock"):
            for action in ("check", "check-test", "lint", "test", "fix"):
                with self.subTest(path=path, action=action):
                    calls = self.selected(path, action=action, strict=True)
                    self.assertTrue(calls)
                    for recipe in recipes:
                        self.assertNotIn(f"rs {recipe}", calls)
        # Only the features they isolate read net-tree.sh, so an edit to it builds nothing here.
        self.assertEqual(self.selected("sh/rs/net-tree.sh", strict=True), [])

    @live
    def test_the_cross_lint_builds_no_wasi_target(self):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            calls = scratch / "calls"
            calls.touch()
            (scratch / "sysroot/bin").mkdir(parents=True)
            nix = scratch / "nix"
            nix.write_text(f"#!/bin/sh\necho {scratch}/sysroot\n")
            cargo = scratch / "sysroot/bin/cargo"
            cargo.write_text(
                f'#!/bin/sh\n[ "$1" != metadata ] || exec {shutil.which("cargo")} "$@"\necho "$*" >>{calls}\n'
            )
            mbx = scratch / "mbx"
            mbx.write_text("#!/bin/sh\n")
            for stub in (nix, cargo, mbx):
                stub.chmod(0o755)
            changed = scratch / "changed"
            changed.write_text("rs/moq-net/src/lib.rs\n")
            env = dict(
                os.environ,
                LOCAL_SUPERVISED="1",
                PATH=f"{scratch}:{snapshot().name}:{os.environ['PATH']}",
                BASH_ENV=os.devnull,
                CARGO_TARGET_DIR=str(scratch / "target"),
                CI_STRICT="1",
            )

            def targets(*command):
                calls.write_text("")
                result = subprocess.run(["bash", *command], cwd=ROOT, env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                return set(re.findall(r"--target[= ](\S+)", calls.read_text()))

            self.assertEqual(
                targets("sh/rs/select.sh", "cross", str(changed)),
                {"aarch64-apple-darwin", "x86_64-pc-windows-msvc", "aarch64-apple-ios"},
            )
            # The lint compiles no bench, so the features only benches need stay off.
            features = re.search(r"--features (moq-cli.*?) --lib", calls.read_text()).group(1).split()
            self.assertIn("moq-cli/play", features)
            self.assertIn("moq-net/_fuzz", features)  # Its fuzz-seeds example needs it.
            self.assertNotIn("moq-relay/_test", features)
            self.assertEqual(targets("sh/rs/cross-lint.sh", "--wasm"), {"wasm32-wasip1"})
            for crate in ("qmux", "moq-stats", "moq-net", "hang", "moq-json", "moq-msf"):
                self.assertIn(f"rs/{crate}/Cargo.toml", calls.read_text())

    @live
    def test_workspace_feature_map_is_generated(self):
        result = subprocess.run(
            ["python3", "sh/rs/workspace-features.py", "--check"],
            cwd=ROOT,
            env=dict(os.environ, PATH=f"{snapshot().name}:{os.environ['PATH']}"),
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_only_selected_packages_and_the_unifier_are_built(self):
        (full,) = test_calls(self.selected("sh/rs/nextest.sh", action="test"))
        self.assertIn(f" --features {DEVICE_FEATURES} ", full)
        self.assertIn("rs play", self.selected("rs/moq-cli/src/main.rs", action="test"))
        self.assertIn("rs play", self.selected("rs/moq-video/src/render/color/tests.rs", action="test"))
        for path, crates in (
            ("rs/moq-audio/src/lib.rs", {"moq-audio", "moq-cli"}),
            ("rs/moq-transcode/src/lib.rs", {"moq-transcode", "moq-cli"}),
            ("rs/moq-relay/tests/integration/cluster_drain.rs", {"moq-relay"}),
            ("rs/moq-bench/src/main.rs", {"moq-bench"}),
        ):
            with self.subTest(path=path):
                (call,) = test_calls(self.selected(path, action="test"))
                build = call.split(" --no-tests=pass -E ", 1)[0]
                self.assertTrue(build.startswith("rs test --package "), build)
                self.assertEqual(tested(build), tested(call) | {"workspace-features"})
                self.assertNotIn("--workspace", build)
                for name in tested(call):
                    self.assertIn(f"workspace-features/{name}", build.split())
                self.assertTrue(crates <= tested(call), call)
                self.assertNotIn("moq-net", tested(call))
        (call,) = test_calls(self.selected("rs/moq-bench/src/main.rs", action="test"))
        self.assertIn("workspace-features/moq-bench", call)
        (call,) = test_calls(self.selected("rs/moq-gst/src/lib.rs", action="test"))
        self.assertIn("moq-gst", call.split(" -E ", 1)[0])

    @live
    def test_sweep_reuses_the_test_build_and_probes_both_schedules(self):
        path = "rs/moq-relay/tests/integration/drain.rs"
        (normal,) = test_calls(self.selected(path, action="test"))
        build = normal.split(" --no-tests=pass -E ", 1)[0]
        random, pct = self.selected(path, action="sweep")
        gst = "rs/moq-gst/src/lib.rs"
        self.assertEqual(self.selected(gst, action="sweep"), [])
        self.assertEqual(self.selected(path, gst, action="sweep"), [random, pct])
        self.assertTrue(random.startswith(build + " --no-fail-fast -E "))
        self.assertTrue(random.endswith(" random 1"))
        self.assertEqual(pct, random.removesuffix(" random 1") + " pct 1")
        self.assertIn("a_stalled_goaway_write_is_still_closed_at_the_deadline", random)
        self.assertIn("a_close_behind_a_blocked_socket_is_bounded", random)
        self.assertIn("ordered_span_yields", random)
        self.assertIn("a_late_cursor_yields_across_missing_rows", random)
        self.assertIn("sim_client", random)
        self.assertNotIn("runtime_uring", random)

    def test_moq_net_tests_replay_cache_oracle_under_random_schedule(self):
        calls = test_calls(self.selected("rs/moq-net/src/lib.rs", action="test", capture_replay=True))
        self.assertEqual(len(calls), 3)
        self.assertTrue(calls[1].endswith("test(/^cache_oracle::found_bugs_stay_fixed::/)"))
        self.assertTrue(calls[2].endswith("test(=route_change::outage_tail_seed_36)"))

    def test_non_moq_net_tests_skip_cache_oracle_replay(self):
        calls = test_calls(self.selected("rs/moq-relay/src/lib.rs", action="test", capture_replay=True))
        self.assertEqual(len(calls), 1)

    def test_kuic_many_reruns_the_test_build(self):
        # The same packages and features, so Cargo compiles nothing again.
        kuic = " -E package(=kuic) & kind(lib)"
        for path in ("rs/kuic/src/lib.rs", "sh/rs/nextest.sh"):
            with self.subTest(path=path):
                build, rerun = test_calls(self.selected(path, action="test"), kuic_many=True)
                self.assertEqual(rerun, build.split(" --no-tests=pass -E ", 1)[0] + kuic)
        calls = self.selected("rs/kuic/src/lib.rs", action="check-test")
        build = next(call for call in calls if call.startswith("rs check-test "))
        self.assertIn(build.replace("rs check-test ", "rs test --no-tests=pass ") + kuic, calls)

    @live
    def test_the_cross_lint_keeps_the_crates_that_name_a_platform(self):
        def cross(strict):
            with tempfile.TemporaryDirectory() as directory:
                scratch = Path(directory)
                # sh/rs/cross-lint.sh asks Nix for its toolchain first; stop there.
                nix = scratch / "nix"
                nix.write_text("#!/bin/sh\nexit 1\n")
                nix.chmod(0o755)
                changed = scratch / "changed"
                changed.write_text("rs/hang/src/lib.rs\n")
                env = dict(
                    os.environ,
                    LOCAL_SUPERVISED="1",
                    PATH=f"{scratch}:{snapshot().name}:{os.environ['PATH']}",
                    BASH_ENV=os.devnull,
                    CARGO_TARGET_DIR=str(scratch / "target"),
                    CARGO_BUILD_JOBS="",
                    QUEST_WORKERS="",
                    GITHUB_ACTIONS="false",
                    CI_STRICT="1" if strict else "",
                )
                result = subprocess.run(
                    ["bash", "sh/rs/select.sh", "cross", str(changed)],
                    cwd=ROOT,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                return re.search(r"^rs: cross-linting the crates that name a platform: (.*)$", result.stdout, re.M)

        # hang names no platform, while moq-mux (a dependent) has macOS tests.
        for strict in (False, True):
            with self.subTest(strict=strict):
                kept = cross(strict).group(1).split()
                self.assertIn("moq-mux", kept)
                self.assertNotIn("hang", kept)

    def cross_lint(self, *args, runs=1, stamp_edit=None, fail="", cargo_jobs=""):
        """Runs cross-lint.sh with stub tools; returns its last result, the Cargo calls, and the Nix build count."""
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            (scratch / "sysroot/bin").mkdir(parents=True)
            (scratch / "target").mkdir()
            calls, builds = scratch / "calls", scratch / "builds"
            stubs = {
                "nix": f'echo >>{builds}\nln -sfn {scratch}/sysroot "$3"\necho {scratch}/sysroot',
                "mbx": "",
                "sysroot/bin/rustc": "",
                "sysroot/bin/cargo": f'echo "$*" >>{calls}\ncase "$*" in *--target={fail or "none"}*) exit 7 ;; esac',
            }
            for name, body in stubs.items():
                (scratch / name).write_text(f"#!/bin/sh\n{body}\n")
                (scratch / name).chmod(0o755)
            env = dict(
                os.environ,
                PATH=f"{scratch}:{os.environ['PATH']}",
                BASH_ENV=os.devnull,
                CARGO_TARGET_DIR=str(scratch / "target"),
                CARGO_BUILD_JOBS=cargo_jobs,
                QUEST_WORKERS="",
                GITHUB_ACTIONS="",
                CHECK_DEDICATED_HOST="",
            )
            for run in range(runs):
                if run and stamp_edit:
                    stamp = scratch / "target/nix-rust-cross.stamp"
                    stamp.write_text(stamp_edit(stamp.read_text()))
                result = subprocess.run(
                    ["bash", "sh/rs/cross-lint.sh", *args], cwd=ROOT, env=env, capture_output=True, text=True
                )
            return result, calls.read_text().splitlines(), len(builds.read_text().splitlines())

    def test_the_cross_lint_reuses_its_toolchain_until_the_flake_changes(self):
        args = ("--package", "moq-msf", "--lib")
        self.assertEqual(self.cross_lint(*args, runs=2)[2], 1)
        # Another flake's hash, and a link the stamp was not written for.
        self.assertEqual(self.cross_lint(*args, runs=2, stamp_edit=lambda text: "x" + text[1:])[2], 2)
        self.assertEqual(self.cross_lint(*args, runs=2, stamp_edit=lambda text: text.rstrip() + "-old\n")[2], 2)

    def test_the_cross_lint_fails_when_either_build_does(self):
        video = ("--package", "path+file:///x/rs/moq-video#0.1.0", "--lib")
        result, calls, _ = self.cross_lint(*video)
        self.assertEqual(result.returncode, 0, result.stderr)
        # Cargo locks a target dir for a whole build, so sharing one would serialize them.
        self.assertEqual(len({re.search(r"--target-dir (\S+)", call).group(1) for call in calls}), 2, calls)
        for target in ("aarch64-apple-ios", "aarch64-apple-darwin"):
            with self.subTest(target=target):
                result, calls, _ = self.cross_lint(*video, fail=target)
                self.assertEqual(result.returncode, 7, result.stderr)
                self.assertEqual(len(calls), 2, calls)

    def test_the_cross_lint_gives_every_target_the_callers_library_selection(self):
        args = ("--package", "moq-video", "--no-default-features", "--features", "capture-screen")
        result, calls, _ = self.cross_lint("--lib-only", *args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 2, calls)
        for call in calls:
            # Bins and examples would turn dev-dependency features on.
            self.assertTrue(call.endswith(f"--lib {' '.join(args)} -- -D warnings"), call)
            self.assertNotIn("--bins", call)
            self.assertNotIn("--examples", call)
        self.assertEqual(
            {target for call in calls for target in re.findall(r"--target=(\S+)", call)},
            {"aarch64-apple-darwin", "x86_64-pc-windows-msvc", "aarch64-apple-ios"},
        )

    def test_the_cross_lint_divides_an_explicit_cargo_budget(self):
        result, calls, _ = self.cross_lint("--package", "path+file:///x/rs/moq-video#0.1.0", "--lib", cargo_jobs="2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(all("-j 1" in call for call in calls))

    def test_platform_crates_finds_each_platform_guard(self):
        script = (ROOT / "sh/rs/select.sh").read_text()
        function = re.search(r"^platform_crates\(\) \{\n.*?^\}\n", script, re.M | re.S).group(0)
        crates = {
            "bare": ("src/lib.rs", "#[cfg(windows)]\nfn f() {}\n"),
            "nested": ("src/lib.rs", "#[cfg(not(unix))]\nfn f() {}\n"),
            "attr": ("src/lib.rs", '#[cfg_attr(target_os = "macos", allow(dead_code))]\nfn f() {}\n'),
            "macro": ("src/lib.rs", "const A: bool = cfg!(unix);\n"),
            "split": ("src/lib.rs", '#[cfg(any(\n\tunix,\n\tfeature = "x",\n))]\nfn f() {}\n'),
            "os": ("src/lib.rs", "use std::os::unix::fs::PermissionsExt;\n"),
            "build": ("build.rs", 'fn main() { std::env::var("CARGO_CFG_TARGET_OS").unwrap(); }\n'),
            "manifest": ("Cargo.toml", "[target.'cfg(unix)'.dependencies]\nlibc = \"1\"\n"),
            "triple": ("Cargo.toml", '[target.x86_64-pc-windows-msvc.dependencies]\nwindows = "1"\n'),
            "libc": ("src/lib.rs", "fn f() {\n\tunsafe { libc::getpid() };\n}\n"),
            "dependency": ("Cargo.toml", '[dependencies]\nnix = { version = "1" }\n'),
            "signal": ("src/lib.rs", "use tokio::signal::unix::SignalKind;\n"),
            "socket": ("src/lib.rs", "use tokio::net::{TcpStream, UnixStream};\n"),
            "plain": ("src/lib.rs", "// Credit windows in unix time.\n#[cfg(test)]\nmod tests {}\n"),
            "width": ("src/lib.rs", '#[cfg(target_pointer_width = "64")]\nfn f() {}\n'),
            "custom": ("Cargo.toml", "[target.'cfg(loom)'.dependencies]\nx = \"1\"\n"),
        }
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            for crate, (path, text) in crates.items():
                file = repo / "rs" / crate / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(text)
            found = subprocess.run(
                ["bash", "-c", f"set -euo pipefail\n{function}platform_crates"],
                cwd=repo,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.split()
        self.assertEqual(found, sorted(crates.keys() - {"plain", "width", "custom"}))

    def test_has_lib_matches_a_selection_that_cargo_can_lint_as_a_library(self):
        script = (ROOT / "sh/rs/select.sh").read_text()
        function = re.search(r"^has_lib\(\) \{\n.*?^\}\n", script, re.M | re.S).group(0)

        def package(name, *kinds):
            return {"name": name, "targets": [{"kind": [kind]} for kind in kinds]}

        metadata = json.dumps(
            {
                "packages": [
                    package("lib", "lib"),
                    package("ffi", "cdylib", "staticlib"),
                    package("cli", "bin"),
                    package("boy", "bin", "example"),
                ]
            }
        )
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            cargo = scratch / "cargo"
            cargo.write_text(f"#!/bin/sh\ncat <<'EOF'\n{metadata}\nEOF\n")
            cargo.chmod(0o755)
            env = dict(os.environ, PATH=f"{scratch}:{os.environ['PATH']}", BASH_ENV=os.devnull)

            def has_lib(packages, names):
                return subprocess.run(
                    ["bash", "-c", f"set -euo pipefail\npackages='{packages}'\n{function}has_lib '{names}'"],
                    cwd=ROOT,
                    env=env,
                    check=True,
                    capture_output=True,
                    text=True,
                ).stdout.strip()

            self.assertEqual(has_lib("x", "lib cli"), "true")
            self.assertEqual(has_lib("x", "ffi"), "true")
            self.assertEqual(has_lib("x", "cli boy"), "false")
            self.assertEqual(has_lib("ALL", ""), "true")

    def test_io_uring_changes_test_the_relay(self):
        for path in ("rs/moq-uring/src/lib.rs", "rs/moq-relay/src/lib.rs"):
            with self.subTest(path=path):
                calls = test_calls(self.selected(path, action="test"))
                self.assertEqual(len(calls), 1, calls)
                self.assertIn("moq-relay", tested(calls[0]))

    def test_net_session_tests_follow_the_library(self):
        for path in ("rs/moq-net/src/lib.rs", "rs/moq-json/src/lib.rs", "rs/moq-net-tests/tests/integration/main.rs"):
            with self.subTest(path=path):
                (call,) = test_calls(self.selected(path, action="test"))
                self.assertIn("moq-net-tests", tested(call))

    def test_out_of_crate_target_selects_its_crate(self):
        # moq-interop builds the Rust interop clients from outside its crate.
        for path in ("test/interop/clients/rust/tail.rs", "test/interop/clients/rust/added.rs"):
            for action in ("lint", "fix"):
                with self.subTest(path=path, action=action):
                    calls = self.selected(path, action=action)
                    self.assertTrue(
                        any(call.startswith(f"rs {action} ") and "/rs/moq-interop#" in call for call in calls), calls
                    )
        self.assertEqual(self.selected("test/interop/compat/container.rs"), [])

    @live
    def test_a_read_selects_its_reader(self):
        for path, crate in (
            # A new relay config, the shape of moq-dev/moq#8459.
            ("test/added/relay.toml", "moq-relay"),
            ("nix/modules/moq-relay.nix", "moq-relay"),
            # A format interpolation stands for one segment.
            ("doc/concept/audio-jitter/added.json", "moq-audio"),
            ("test/interop/added.ts", "moq-net"),
            ("test/max-age/client.ts", "moq-tokio"),
            # The pages their specs and routes are checked against.
            ("doc/bin/cli.md", "moq-cli"),
            ("doc/bin/cli/added.md", "moq-cli"),
            ("doc/bin/relay/http.md", "moq-relay"),
            ("rs/moq-cli/README.md", "moq-cli"),
            ("rs/moq-relay/README.md", "moq-relay"),
            # A bench module another crate's bench includes, beside a bench-only change.
            ("rs/moq-net/benches/session/added.rs", "moq-relay"),
        ):
            with self.subTest(path=path):
                (call,) = test_calls(self.selected(path, action="test"))
                self.assertIn(crate, tested(call))
        for path in ("test/interop/clients/js/added.ts", "doc/concept/audio-jitter/clock/reference.ts"):
            with self.subTest(path=path):
                self.assertEqual(self.selected(path), [])

    @live
    def test_dispatch_scope_covers_rust_reads(self):
        # `just gh check` runs this on every Rust diff, so a new read outside rs/
        # fails before its file's next change skips the test that reads it.
        scope = dispatch_scope()
        reads = rust_reads()
        for crate, glob, source in reads:
            if glob.startswith("rs/"):
                continue
            # A `../` string that is no path, such as a path-traversal test input
            # in a file that mentions CARGO_MANIFEST_DIR, also lands here.
            hint = "; if that literal is no path, keep it out of files that mention CARGO_MANIFEST_DIR"
            with self.subTest(crate=crate, glob=glob, source=source):
                self.assertTrue(glob, f"{crate} reads the whole repository at {source}; name the files it reads{hint}")
                for probe in read_probes(glob):
                    self.assertRegex(
                        probe,
                        scope,
                        f"{crate} reads {glob} at {source}, which sh/dispatch.d/rust.sh's rs scope misses{hint}",
                    )
        # Test memos share strict and non-strict runs only when none of the
        # selected crates read CI_STRICT.
        script = (ROOT / "sh/rs/select.sh").read_text()
        registered = re.search(r"if wants '\(([^']+)\)'; then echo strict;", script).group(1)
        files = subprocess.check_output(
            ["git", "-c", "grep.threads=8", "grep", "--untracked", "-l", "CI_STRICT", "--", "rs/*.rs"],
            cwd=ROOT,
            text=True,
        )
        owners = {Path(p["manifest_path"]).parent: p["name"] for p in json.loads(cargo_metadata())["packages"]}

        def owner(path):
            return next(owners[parent] for parent in (ROOT / path).parents if parent in owners)

        self.assertEqual(owner("rs/kio/macros/src/lib.rs"), "kio-macros")
        self.assertEqual(set(registered.split("|")), {owner(path) for path in files.splitlines()})
        # The lister still finds the read behind moq-dev/moq#8459.
        self.assertIn(("rs/moq-relay", "test/**/*.toml"), [(crate, glob) for crate, glob, _ in reads])

    def test_reads_handles_nul_bytes_and_colon_lines(self):
        # Literal NUL bytes, colon-prefixed lines, and missing trailing newlines
        # must not shift file framing or line numbers in sh/rs/reads.sh.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            (repo / "rs/a/src").mkdir(parents=True)
            (repo / "rs/a/Cargo.toml").write_text('[package]\nname = "a"\n')
            (repo / "rs/a/src/lib.rs").write_bytes(
                b'const A: &str = "\x00"; const B: &str = include_str!("../../shared.txt");\n'
                b":not_a_header\n"
                b"\n"
                b' const D: &str = include_str!("../../tail.txt");'
            )
            (repo / "rs/b/src").mkdir(parents=True)
            (repo / "rs/b/Cargo.toml").write_text('[package]\nname = "b"\n')
            (repo / "rs/b/src/caf\u00e9.rs").write_bytes(b'const C: &str = include_str!("../../other.txt");')

            result = subprocess.run(
                ["bash", str(ROOT / "sh/rs/reads.sh")],
                cwd=repo,
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                result.stdout.splitlines(),
                [
                    "rs/a rs/shared.txt rs/a/src/lib.rs:1",
                    "rs/a rs/tail.txt rs/a/src/lib.rs:4",
                    "rs/b rs/other.txt rs/b/src/caf\u00e9.rs:1",
                ],
            )

    def test_reads_sees_an_include_that_opens_on_the_line_before_its_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            (repo / "rs/a/src").mkdir(parents=True)
            (repo / "rs/a/Cargo.toml").write_text('[package]\nname = "a"\n')
            (repo / "rs/a/src/lib.rs").write_text(
                'const A: &str = include_str!(\n    "../../shared.txt",\n);\n'
                'const DIR: &str = env!("CARGO_MANIFEST_DIR");\n'
                'fn f() { let _ = std::fs::read(format!("{}/../fixture.bin", DIR)); }\n'
            )
            result = subprocess.run(
                ["bash", str(ROOT / "sh/rs/reads.sh")], cwd=repo, check=True, capture_output=True, text=True
            )
            self.assertEqual(
                result.stdout.splitlines(),
                [
                    "rs/a rs/fixture.bin rs/a/src/lib.rs:5",
                    "rs/a rs/shared.txt rs/a/src/lib.rs:1",
                ],
            )

    def test_reads_lists_proofs_and_docs_inside_the_crate(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            (repo / "rs/a/src").mkdir(parents=True)
            (repo / "rs/a/Cargo.toml").write_text('[package]\nname = "a"\n')
            (repo / "rs/a/src/lib.rs").write_text(
                '#![doc = include_str!("../README.md")]\nconst COMMAND: &str = "verify";\n'
            )
            (repo / "rs/a/src/test.rs").write_text(
                'let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();\n'
                'Path::new(&root).join("verify").join("One.agda");\n'
                'Path::new(&root)\n    .join("verify/route");\n'
                'format!("{root}/verify-two/{name}.txt");\n'
                'concat!(env!("CARGO_MANIFEST_DIR"), "/MIGRATE.md");\n'
                'Path::new(&root).join("src/data.txt");\n'
            )
            result = subprocess.run(
                ["bash", str(ROOT / "sh/rs/reads.sh")], cwd=repo, check=True, capture_output=True, text=True
            )
            self.assertEqual(
                result.stdout.splitlines(),
                [
                    "rs/a rs/a/MIGRATE.md rs/a/src/test.rs:6",
                    "rs/a rs/a/README.md rs/a/src/lib.rs:1",
                    "rs/a rs/a/verify rs/a/src/test.rs:2",
                    "rs/a rs/a/verify-two/*.txt rs/a/src/test.rs:5",
                    "rs/a rs/a/verify/route rs/a/src/test.rs:4",
                ],
            )

    def test_dispatch_scope_covers_out_of_crate_targets(self):
        scope = dispatch_scope()
        metadata = json.loads(
            subprocess.check_output(["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=ROOT, text=True)
        )
        root = Path(metadata["workspace_root"])
        directories = set()
        for package in metadata["packages"]:
            crate = Path(package["manifest_path"]).parent
            for target in package["targets"]:
                source = Path(os.path.normpath(target["src_path"]))
                if not source.is_relative_to(crate):
                    directories.add(source.parent.relative_to(root).as_posix())
        self.assertIn("test/interop/clients/rust", directories)
        for directory in sorted(directories):
            with self.subTest(directory=directory):
                self.assertRegex(f"{directory}/added.rs", scope)

    @live
    def test_a_bench_selects_only_its_crate(self):
        bench = "rs/moq-stats/benches/producer_tick.rs"
        calls = self.selected(bench)
        self.assertTrue(any("#moq-stats@" in call or "/rs/moq-stats#" in call for call in calls), calls)
        self.assertFalse(any("moq-relay" in call or "moq-cli" in call for call in calls), calls)
        (call,) = test_calls(self.selected(bench, action="test"))
        self.assertEqual(tested(call), {"moq-stats"})
        (call,) = test_calls(self.selected(bench, "rs/moq-stats/src/lib.rs", action="test"))
        self.assertIn("moq-relay", tested(call))

    def selected_crates(self, *paths, lock_seeds=None):
        """The crates whose tests a diff runs, by name."""
        calls = test_calls(self.selected(*paths, action="test", lock_seeds=lock_seeds))
        if not calls:
            return set()
        (call,) = calls
        return tested(call)

    def test_a_lockfile_change_selects_the_crates_it_reaches(self):
        # A seed selects what a change to its source would: itself and its dependents.
        source = self.selected_crates("rs/moq-stats/src/lib.rs")
        self.assertIn("moq-relay", source)
        self.assertNotIn("moq-net", source)
        for path in ("Cargo.lock", "Cargo.toml"):
            with self.subTest(path=path):
                self.assertEqual(self.selected_crates(path, lock_seeds=["moq-stats"]), source)
        # The workspace's own lints run only beside a crate, so reaching none still runs everything.
        for seeds in (["ALL"], None, []):
            with self.subTest(seeds=seeds):
                calls = self.selected("Cargo.lock", action="test", lock_seeds=seeds)
                self.assertTrue(any(call.split()[:3] == ["rs", "test", "--workspace"] for call in calls), calls)

    @live
    def test_a_target_change_selects_only_its_crate(self):
        # No crate depends on another's tests or examples, so their changes stop there.
        for path, crate in (
            ("rs/moq-net/tests/added.rs", "moq-net"),
            ("rs/moq-net/examples/added.rs", "moq-net"),
            # A read from a target, here moq-tokio's integration tests, is a target change too.
            ("rs/moq-net/tests/range-table.json", "moq-tokio"),
            # moq-relay's bench includes moq-net's session bench, which includes this helper.
            ("rs/moq-net/tests/integration/support/harness.rs", "moq-relay"),
        ):
            with self.subTest(path=path):
                crates = self.selected_crates(path)
                self.assertIn(crate, crates)
                # moq-cli depends on each of these crates, not on their targets.
                self.assertNotIn("moq-cli", crates)
        # A library that reads its own tests/ still reaches its dependents: moq-auth's `_fuzz` feature compiles this in.
        self.assertIn("moq-cli", self.selected_crates("rs/moq-auth/tests/corpus.json"))

    def test_cfg_test_source_modules_only_select_the_owning_crate(self):
        for path in (
            "rs/moq-net/src/model/track/test.rs",
            "rs/moq-net/src/model/track/test/added.rs",
            "rs/moq-net/src/model/track/track_test.rs",
            "rs/moq-net/src/model/track/track_tests/added.rs",
        ):
            with self.subTest(path=path):
                self.assertEqual(self.selected_crates(path), {"moq-net"})
        self.assertIn("kio-macros", self.selected_crates("rs/kio/macros/src/sim_test.rs"))
        self.assertIn("kio", self.selected_crates("rs/kio/macros/src/sim_test.rs"))

    @live
    def test_an_unread_proof_or_doc_selects_nothing(self):
        # Nothing builds or reads these, the shape of moq-dev/moq#10253.
        for path in (
            "rs/kixel-net/verify/warm/WarmSettle.tla",
            "rs/moq-net/verify/added/Added.cfg",
            "rs/moq-net/verify-verus/README.md",
            "rs/moq-net/README.md",
            "rs/moq-net/MIGRATE.md",
            "rs/kio/macros/CHANGELOG.md",
        ):
            for action in ("lint", "test"):
                with self.subTest(path=path, action=action):
                    self.assertEqual(self.selected(path, action=action, strict=True), [])
        # The cross lint runs no recipe to record, so its own report says it skipped.
        with tempfile.NamedTemporaryFile("w") as changed:
            changed.write("rs/kixel-net/verify/warm/WarmSettle.tla\n")
            changed.flush()
            path = f"{snapshot().name}:{os.environ['PATH']}"
            env = dict(os.environ, PATH=path, LOCAL_SUPERVISED="1", BASH_ENV=os.devnull, CI_STRICT="1")
            report = subprocess.check_output(
                ["bash", "sh/rs/select.sh", "cross", changed.name], cwd=ROOT, env=env, text=True
            )
        self.assertEqual(report, "rs: no crates affected; skipping.\n")

    @live
    def test_a_proof_or_doc_selects_only_its_readers(self):
        # A proof beside a source leaves the source's selection alone.
        source = "rs/moq-stats/src/lib.rs"
        self.assertEqual(
            self.selected_crates("rs/kixel-net/verify/warm/WarmSettle.tla", source), self.selected_crates(source)
        )
        # kixel-net's route tests read these vectors at run time, and its dependents never do.
        for path in ("Vectors.agda", "Claim.agda"):
            with self.subTest(path=path):
                self.assertEqual(self.selected_crates(f"rs/kixel-net/verify/route-algebra/{path}"), {"kixel-net"})
        # kio's library docs include its README.
        self.assertTrue({"kio", "moq-net"} <= self.selected_crates("rs/kio/README.md"))
        # Rust and manifests stay a library change, even among proofs.
        for path in ("rs/moq-net/src/lib.rs", "rs/moq-net/verify-verus/Cargo.toml", "rs/moq-net/verify/added.rs"):
            with self.subTest(path=path):
                self.assertTrue({"moq-net", "moq-relay"} <= self.selected_crates(path))

    @live
    def test_library_test_modules_are_test_only(self):
        # sh/rs/select.sh stops a read from a `test` or `tests` module at its crate.
        declared = 0
        for source in (ROOT / "rs").glob("**/src/**/*.rs"):
            text = source.read_text()
            if "mod test" not in text:
                continue
            for module in re.finditer(r"((?:^\s*#\[.*\]\n)*)^\s*(?:pub(?:\(.*?\))? )?mod tests?;", text, re.M):
                declared += 1
                with self.subTest(source=source.relative_to(ROOT), line=text[: module.end()].count("\n") + 1):
                    self.assertRegex(module[1], r"#\[cfg\((all\()?test\b")
        self.assertGreater(declared, 0)

    @live
    def test_shared_resume_regressions_select_net(self):
        path = "vectors/resume-model/regressions.json"
        self.assertRegex(path, dispatch_scope())
        self.assertIn("moq-net", self.selected_crates(path))

    @live
    def test_shared_json_regressions_select_the_codec(self):
        for codec in ("snapshot", "window"):
            path = f"vectors/json/{codec}-regressions.json"
            with self.subTest(path=path):
                self.assertRegex(path, dispatch_scope())
                self.assertIn("moq-json", self.selected_crates(path))

    def test_a_fuzz_shim_selects_the_crate_it_fuzzes(self):
        # fuzz/ is outside the workspace, so its shims would otherwise select nothing.
        self.assertIn("moq-net", self.selected_crates("fuzz/fuzz_targets/moq-net/lite.rs"))
        self.assertTrue({"kuic-sock", "moq-auth"} <= self.selected_crates("fuzz/Cargo.toml"))
        self.assertRegex("fuzz/fuzz_targets/moq-net/lite.rs", dispatch_scope())

    @live
    def test_a_nested_crate_owns_its_files(self):
        # kio-macros sits at rs/kio/macros, inside kio's directory.
        self.assertTrue({"kio-macros", "kio", "moq-net"} <= self.selected_crates("rs/kio/macros/src/lib.rs"))
        for path in ("rs/kio/macros/tests/integration/ui.rs", "rs/kio/macros/tests/ui/added.rs"):
            with self.subTest(path=path):
                self.assertEqual(self.selected_crates(path), {"kio-macros"})

    def test_the_transports_sit_below_moq_net(self):
        # qmux and kuic take their shared types from kixel-net, so a moq-net edit rebuilds neither.
        crates = self.selected_crates("rs/moq-net/src/lib.rs")
        self.assertTrue({"qmux", "kuic"}.isdisjoint(crates))
        self.assertIn("qmux", self.selected_crates("rs/kixel-net/src/lib.rs"))

    def test_a_dev_dependency_stops_at_its_dependent(self):
        # hang's tests run on moq-tokio, but hang's library and its dependents do not.
        crates = self.selected_crates("rs/moq-tokio/src/lib.rs")
        self.assertIn("hang", crates)
        self.assertIn("moq-relay", crates)
        self.assertNotIn("moq-mux", crates)
        self.assertIn("moq-mux", self.selected_crates("rs/hang/src/lib.rs"))

    def test_a_bench_alone_enables_its_required_features(self):
        # Alone in the selection, no dependent turns these on, and cargo would
        # skip the targets without a word. Benches are linted in check mode
        # during `lint`, not linked during `test`.
        for bench, feature in (
            ("rs/moq-stats/benches/producer_tick.rs", "bench"),
            ("rs/moq-net/benches/codec.rs", "_fuzz"),
            ("rs/moq-relay/benches/session.rs", "_test"),
            ("rs/kuic/benches/wire.rs", "_fuzz"),
        ):
            with self.subTest(bench=bench):
                (call,) = [
                    call for call in self.selected(bench, action="lint-targets") if call.startswith("rs lint-targets ")
                ]
                self.assertIn(feature, call.split(" --features ", 1)[1].split())
                self.assertIn("--bench ", call)
                self.assertNotIn("--benches", call)
                (test_call,) = test_calls(self.selected(bench, action="test"))
                self.assertNotIn("--benches", test_call)
                self.assertNotIn("--examples", test_call)

    def test_lint_targets_plan_every_target_with_required_features(self):
        # The arguments name every bench and example, so Cargo refuses a target
        # whose required features are off rather than skipping it, and macOS
        # refuses a qualified `package/feature` under `--package`. Planning the
        # real arguments (the unit graph needs no compile) fails on either.
        script = (ROOT / "sh/rs/select.sh").read_text()
        function = re.search(r"^lint_target_args\(\) \{\n.*?^\}\n", script, re.M | re.S).group(0)
        env = dict(os.environ, BASH_ENV=os.devnull)
        args = subprocess.run(
            ["bash", "-c", f"set -euo pipefail\npackages=ALL\n{function}lint_target_args ''"],
            cwd=ROOT,
            env=env,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.splitlines()
        self.assertIn("--example", args)
        subprocess.run(
            ["cargo", "check", "--locked", "--unit-graph", "-Zunstable-options", *args],
            cwd=ROOT,
            env=dict(env, RUSTC_BOOTSTRAP="1"),
            check=True,
            capture_output=True,
            text=True,
        )


class MetadataTest(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        directory = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(directory.cleanup)
        self.scratch = Path(directory.name)
        self.calls = self.scratch / "calls"
        self.fixture = self.scratch / "metadata"
        self.changed = self.scratch / "changed"
        self.changed.write_text("rs/seed/src/lib.rs\n")
        self.env = dict(
            os.environ,
            LOCAL_SUPERVISED="1",
            BASH_ENV=os.devnull,
            GITHUB_ACTIONS="false",
            PATH=f"{self.scratch}:{os.environ['PATH']}",
            SELECT_CALLS=str(self.calls),
            TEST_METADATA=str(self.fixture),
            CC=str(self.scratch / "cc"),
            TMPDIR=str(self.scratch),
        )
        for name, source in (
            ("cargo", '#!/bin/sh\ncat "$TEST_METADATA"\n'),
            ("just", '#!/bin/sh\nprintf "%s\\n" "$*" >> "$SELECT_CALLS"\n'),
            # Stop after artifact selection, before compiling or linking anything.
            ("cc", '#!/bin/sh\nprintf "%s\\n" "$*" >> "$SELECT_CALLS"\nexit 77\n'),
        ):
            tool = self.scratch / name
            tool.write_text(source)
            tool.chmod(0o755)

    def metadata(self):
        return {
            "workspace_root": "/",
            "packages": [
                {
                    "name": name,
                    "id": f"path+file:///rs/{name}#1.0.0",
                    "manifest_path": f"/rs/{name}/Cargo.toml",
                    "targets": [{"src_path": f"/rs/{name}/src/lib.rs"}],
                    "dependencies": [{"name": dep} for dep in deps],
                }
                for name, deps in (("seed", []), ("dependent", ["seed"]))
            ],
        }

    def run_selection(self, script="select", fixture=None):
        self.fixture.write_text(json.dumps(fixture) if fixture is not None else "{")
        self.calls.unlink(missing_ok=True)
        args = ["test", str(self.changed)] if script == "select" else []
        return subprocess.run(
            ["bash", f"sh/rs/{script}.sh", *args], cwd=ROOT, env=self.env, capture_output=True, text=True
        )

    def assert_failed_selection(self, result):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("jq:", result.stderr)
        self.assertFalse(self.calls.exists(), self.calls.read_text() if self.calls.exists() else "")
        self.assertNotIn("skipping", result.stdout)

    def test_valid_metadata_selects_dependents_without_errors(self):
        result = self.run_selection(fixture=self.metadata())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        (call,) = self.calls.read_text().splitlines()
        self.assertTrue(call.startswith("rs test --package ") and "workspace-features/" in call, call)
        self.assertTrue(call.endswith(" --no-tests=pass -E package(=dependent) | package(=seed)"), call)

    def test_a_binary_alone_enables_its_required_features(self):
        # A binary-only package with required-features needs those flags enabled
        # or Cargo builds no targets and its tests never run.
        metadata = {
            "workspace_root": "/",
            "packages": [
                {
                    "name": "seed",
                    "id": "path+file:///rs/seed#1.0.0",
                    "manifest_path": "/rs/seed/Cargo.toml",
                    "targets": [
                        {
                            "src_path": "/rs/seed/src/main.rs",
                            "kind": ["bin"],
                            "test": True,
                            "required-features": ["openh264"],
                        }
                    ],
                    "dependencies": [],
                }
            ],
        }
        self.changed.write_text("rs/seed/src/main.rs\n")
        result = self.run_selection(fixture=metadata)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        (call,) = self.calls.read_text().splitlines()
        self.assertIn("seed/openh264", call.split(" --features ", 1)[1].split())

    def test_malformed_metadata_stops_before_running_tests(self):
        for field in ("json", "manifest_path", "workspace_root", "targets", "dependencies"):
            with self.subTest(field=field):
                metadata = self.metadata()
                if field == "workspace_root":
                    del metadata[field]
                elif field != "json":
                    # Keep the first package valid so a stream can emit partial output.
                    del metadata["packages"][1][field]
                self.assert_failed_selection(self.run_selection(fixture=None if field == "json" else metadata))

    def test_a_crate_is_found_by_its_directory_not_its_name(self):
        metadata = self.metadata()
        seed = metadata["packages"][0]
        seed.update(name="renamed", id="path+file:///rs/seed#renamed@1.0.0")
        metadata["packages"][1]["dependencies"] = [{"name": "renamed"}]
        # A committed fuzz regression belongs to the crate whose tests replay it.
        self.changed.write_text("rs/seed/fuzz/regressions/target/crash\n")
        result = self.run_selection(fixture=metadata)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("rs: selecting dependent renamed", result.stdout)
        (call,) = self.calls.read_text().splitlines()
        self.assertTrue(call.startswith("rs test --package ") and "workspace-features/" in call, call)
        self.assertTrue(call.endswith(" --no-tests=pass -E package(=dependent) | package(=renamed)"), call)

    def test_windows_workspace_features_use_lf(self):
        jq = self.scratch / "jq"
        jq.write_text(
            "#!/usr/bin/env bash\nset -eo pipefail\n"
            f'real="{shutil.which("jq")}"\n'
            'if [[ $1 == --binary || $1 == -b ]]; then exec "$real" "$@"; fi\n'
            '"$real" "$@" | awk \'{printf "%s\\r\\n", $0}\'\n'
        )
        jq.chmod(0o755)
        metadata = self.metadata()
        for package in metadata["packages"]:
            package["targets"][0]["required-features"] = ["play"]
        self.fixture.write_text(json.dumps(metadata))
        (self.scratch / "cargo").write_text(
            '#!/bin/sh\nif [ "$1" = metadata ]; then cat "$TEST_METADATA"; else printf "%s\\n" "$@"; fi\n'
        )
        result = subprocess.run(
            ["bash", "sh/rs/select.sh", "platform", "--all"], cwd=ROOT, env=self.env, capture_output=True, check=True
        )
        self.assertIn(b" dependent/play seed/play\n", result.stdout)
        self.assertNotIn(b"\r", result.stdout)

    def test_every_jq_failure_stops_selection_even_after_partial_output(self):
        jq = self.scratch / "jq"
        jq.write_text(
            "#!/usr/bin/env bash\nset -eu\n"
            'count_file="$TEST_METADATA.count"\nlock_dir="$TEST_METADATA.lock"\n'
            # Pipeline stages (e.g. reads.sh | jq) invoke this wrapper concurrently;
            # serialize counter updates with an atomic mkdir lock before exec.
            f'if [[ "$*" == "--binary -n null" ]]; then exec "{shutil.which("jq")}" "$@"; fi\n'
            'while ! mkdir "$lock_dir" 2>/dev/null; do sleep 0.005; done\n'
            "count=0\n"
            'if [[ -f "$count_file" ]]; then read -r count <"$count_file"; fi\n'
            'count=$((count + 1))\nprintf "%s\\n" "$count" >"$count_file"\n'
            'rmdir "$lock_dir"\n'
            'if [[ "$count" == "$FAIL_JQ" ]]; then\n'
            '    echo "partial output"\n    echo "jq: injected failure" >&2\n    exit 7\nfi\n'
            f'exec "{shutil.which("jq")}" "$@"\n'
        )
        jq.chmod(0o755)
        self.env["FAIL_JQ"] = "0"
        result = self.run_selection(fixture=self.metadata())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        stages = int(self.fixture.with_suffix(".count").read_text())
        for stage in sorted({1, stages}):
            with self.subTest(stage=stage):
                self.fixture.with_suffix(".count").unlink(missing_ok=True)
                self.env["FAIL_JQ"] = str(stage)
                result = self.run_selection(fixture=self.metadata())
                self.assert_failed_selection(result)
                self.assertEqual(result.returncode, 7, result.stdout + result.stderr)

    def test_c_artifact_and_header_selection_rejects_partial_json_streams(self):
        include = self.scratch / "include"
        include.mkdir()
        (include / "moq.h").touch()
        artifact = {"reason": "compiler-artifact", "filenames": [str(self.scratch / "libmoq.a")]}
        header = {
            "reason": "build-script-executed",
            "package_id": "path+file:///rs/libmoq#1.0.0",
            "out_dir": str(self.scratch),
        }
        # Cargo emits a stream, not an array. Both selectors must reject an
        # error even when another record supplied the artifact they wanted.
        for malformed in (None, {"reason": "compiler-artifact"}, {"reason": "build-script-executed"}):
            with self.subTest(malformed=malformed):
                stream = "\n".join(json.dumps(record) for record in (artifact, header))
                stream += "\n" + ("{" if malformed is None else json.dumps(malformed))
                self.fixture.write_text(stream)
                result = subprocess.run(
                    ["bash", "sh/rs/c-tests.sh"], cwd=ROOT, env=self.env, capture_output=True, text=True
                )
                self.assert_failed_selection(result)
        self.fixture.write_text("\n".join(json.dumps(record) for record in (artifact, header)))
        result = subprocess.run(["bash", "sh/rs/c-tests.sh"], cwd=ROOT, env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 77, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertIn(f"-I{include}", self.calls.read_text())


class RecipeTest(unittest.TestCase):
    def test_unexecuted_bench_is_not_compiled(self):
        for source in ("lib.rs", "main.rs"):
            with self.subTest(source=source), tempfile.TemporaryDirectory() as directory:
                scratch = Path(directory)
                (scratch / "src").mkdir()
                (scratch / "benches").mkdir()
                (scratch / "Cargo.toml").write_text(
                    '[package]\nname = "nextest-target-probe"\nversion = "0.0.0"\nedition = "2024"\n'
                    '[workspace]\n[[bench]]\nname = "unexecuted"\nharness = false\n'
                )
                (scratch / "Cargo.lock").write_text(
                    'version = 4\n[[package]]\nname = "nextest-target-probe"\nversion = "0.0.0"\n'
                )
                (scratch / "src" / source).write_text(
                    "#[test] fn runs() { assert_eq!(1 + 1, 2); }\n" + ("fn main() {}\n" if source == "main.rs" else "")
                )
                (scratch / "benches/unexecuted.rs").write_text(
                    'compile_error!("nextest must not compile a benchmark it never runs");\nfn main() {}\n'
                )
                env = dict(os.environ, LOCAL_SUPERVISED="1", BASH_ENV=os.devnull, NEXTEST_PROFILE="default")
                result = subprocess.run(
                    ["just", "rs", "test", "--manifest-path", str(scratch / "Cargo.toml")],
                    cwd=ROOT,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_lint_targets_checks_bench_without_compiling_lib_unit_tests(self):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            (scratch / "src").mkdir()
            (scratch / "benches").mkdir()
            (scratch / "Cargo.toml").write_text(
                '[package]\nname = "lint-target-probe"\nversion = "0.0.0"\nedition = "2024"\n'
                '[workspace]\n[[bench]]\nname = "checked"\nharness = false\n'
            )
            (scratch / "Cargo.lock").write_text(
                'version = 4\n[[package]]\nname = "lint-target-probe"\nversion = "0.0.0"\n'
            )
            (scratch / "src/lib.rs").write_text(
                "pub fn ok() -> u32 { 1 }\n"
                "#[cfg(test)]\n"
                'mod tests { compile_error!("lint-targets must not compile lib unit tests"); }\n'
            )
            (scratch / "benches/checked.rs").write_text("fn main() { let v: &[u8] = &[]; let _ = v.len() == 0; }\n")
            env = dict(os.environ, LOCAL_SUPERVISED="1", BASH_ENV=os.devnull)
            # Clippy warning in the bench is caught without compiling lib unit tests.
            result = subprocess.run(
                ["just", "rs", "lint-targets", "--manifest-path", str(scratch / "Cargo.toml"), "--bench", "checked"],
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("clippy::len_zero", result.stderr)
            self.assertNotIn("must not compile lib unit tests", result.stderr)
            (scratch / "benches/checked.rs").write_text("fn main() { let v: &[u8] = &[]; let _ = v.is_empty(); }\n")
            result = subprocess.run(
                ["just", "rs", "lint-targets", "--manifest-path", str(scratch / "Cargo.toml"), "--bench", "checked"],
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class FeatureTest(unittest.TestCase):
    def trace(self, owner, *args, direct_dependencies="", expected_returncode=0, without_nix=None):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            calls = scratch / "calls"
            cargo = scratch / "cargo"
            cargo.write_text(CARGO_STUB)
            # cross-lint.sh's toolchain, which falls through to the stub cargo.
            (scratch / "sysroot/bin").mkdir(parents=True)
            for name, body in {
                "nix": f'ln -sfn {scratch}/sysroot "$3"\necho {scratch}/sysroot',
                "mbx": "",
                "sysroot/bin/rustc": "",
            }.items():
                (scratch / name).write_text(f"#!/bin/sh\n{body}\n")
                (scratch / name).chmod(0o755)
            cargo.chmod(0o755)
            env = dict(
                os.environ,
                LOCAL_SUPERVISED="1",
                CARGO_TARGET_DIR=str(scratch / "target"),
                # One job runs the iOS lint before the others, so the calls keep their order.
                CARGO_BUILD_JOBS="1",
                PATH=f"{scratch}:{os.environ['PATH']}",
                FEATURE_CALLS=str(calls),
                FEATURE_DIRECT_DEPENDENCIES=direct_dependencies,
                BASH_ENV=os.devnull,
            )
            if without_nix:
                (scratch / "nix").unlink()
                for tool in ("bash", "dirname", "git", "grep", "mkdir", "readlink", "uname"):
                    (scratch / tool).symlink_to(shutil.which(tool))
                env.update(PATH=str(scratch), OSTYPE=without_nix)
            result = subprocess.run(
                ["bash", f"sh/rs/{owner}.sh", *args], cwd=ROOT, env=env, capture_output=True, text=True
            )
            self.assertEqual(result.returncode, expected_returncode, result.stdout + result.stderr)
            return calls.read_text().replace(str(scratch), "SCRATCH").splitlines()

    def test_mux_keeps_tokio_out_of_its_direct_dependencies(self):
        self.trace("net-tree", direct_dependencies="kio v1 [runtime]")
        for direct in ("tokio v1 []", "mp4-atom v1 [tokio]"):
            with self.subTest(direct=direct):
                self.trace("net-tree", direct_dependencies=direct, expected_returncode=1)

    def test_media_keeps_dependency_contracts_and_vpx_tests(self):
        mux = "moq-mux v1 [mp4,xml]"
        boundary = self.trace("media-features", direct_dependencies=mux)
        exhaustive = self.trace("media-features", "--all", direct_dependencies=mux)
        self.assertEqual(sum(call.startswith("check ") for call in boundary), 5)
        self.assertEqual(sum(call.startswith("check ") for call in exhaustive), 11)
        for features in ("", "capture-camera", "capture-screen", "capture", "render"):
            with self.subTest(features=features):
                selection = f" --lib --package moq-video --no-default-features --features {features} -- -D warnings"
                # macOS with Windows, then iOS.
                self.assertEqual(sum(call.endswith(selection) for call in boundary), 2)
        self.assertFalse(any(" --all-targets " in call for call in boundary))
        self.assertTrue(any(" --all-targets " in call for call in exhaustive))
        self.assertEqual(
            [call for call in boundary if not call.startswith("check ")],
            [call for call in exhaustive if not call.startswith("check ")],
        )

    def test_media_without_nix(self):
        for host in ("darwin", "msys", "linux-gnu"):
            with self.subTest(host=host):
                calls = self.trace(
                    "media-features",
                    direct_dependencies="moq-mux v1 [mp4]",
                    without_nix=host,
                    expected_returncode=int(host == "linux-gnu"),
                )
                self.assertTrue(any(call.startswith("clippy ") for call in calls))

    def test_media_requires_cmaf_in_the_players(self):
        self.trace("media-features", direct_dependencies="moq-mux v1 [flv,ts]", expected_returncode=1)


CARGO_STUB = r"""#!/usr/bin/env bash
printf '%s\n' "$*" >> "$FEATURE_CALLS"
if [[ $1 == tree ]]; then
 if [[ "$*" == *'--format '* ]]; then
  printf '%s\n' "${FEATURE_DIRECT_DEPENDENCIES:-}"
  exit 0
 fi
 echo 'root v1'
 case "$*" in
  *'-p moq-srt'*) printf 'crc v1\nisolang v1\nkodecs-mpegts v1\n' ;;
  *'--features openh264'*) printf 'openh264 v1\nopenh264-sys2 v1\n' ;;
  *'--features nvidia'*) echo 'kodecs-nvenc v1' ;;
  *'--features vpx'*) echo 'libvpx-native-sys v1' ;;
  *'--features render'*) echo 'wgpu v1' ;;
  *'--features capture,pipewire'*) echo 'cpal v1' ;;
  *'--features capture-camera'*)
   printf 'kodecs-v4l v1\nzune-jpeg v1\n'
   if [[ "$*" == *'aarch64-apple-'* ]]; then echo 'objc2-av-foundation v1'; fi
   ;;
  *'--features capture-screen'*)
   printf 'x11rb v1\nx11rb-protocol v1\n'
   if [[ "$*" == *'aarch64-apple-darwin'* ]]; then
    printf 'objc2-screen-capture-kit v1\nobjc2-app-kit v1\nobjc2-core-graphics v1\n'
   elif [[ "$*" == *'aarch64-apple-ios'* ]]; then
    printf 'objc2-replay-kit v1\nobjc2-ui-kit v1\n'
   fi
   ;;
  *'--features capture'*)
   printf 'kodecs-v4l v1\nzune-jpeg v1\nx11rb v1\nx11rb-protocol v1\n'
   ;;
 esac
fi
"""


if __name__ == "__main__":
    if only_live := sys.argv[1:] == ["--live"]:
        sys.argv.pop()
    parallel_tests.main(
        sys.modules[__name__], lambda case: not only_live or hasattr(getattr(case, case._testMethodName), "live")
    )
