"""Nightly groups report a failure without hiding independent later benchmarks."""

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import parallel_tests

ROOT = Path(__file__).resolve().parents[2]


class FeaturesTest(unittest.TestCase):
    def run_features(self, failures=(), nested=False, leaks=(), recipe="features"):
        runner = shutil.which("just")
        (ROOT / ".tmp").mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=ROOT / ".tmp") as directory:
            scratch = Path(directory)
            calls = scratch / "calls"
            for command in ("just", "cargo"):
                stub = scratch / command
                stub.write_text(
                    textwrap.dedent("""\
                    #!/usr/bin/env python3
                    import json, os, subprocess, sys
                    from pathlib import Path
                    args = sys.argv[1:]
                    call = [os.path.basename(sys.argv[0]), *[
                        'mir=<output>' if arg.startswith('mir=') else arg for arg in args
                    ]]
                    with open(os.environ['FEATURE_CALLS'], 'a') as output:
                        output.write(json.dumps(call) + '\\n')
                    if call in json.loads(os.environ['FEATURE_FAILURES']):
                        sys.exit(1)
                    if call[0] == 'just':
                        if os.environ['FEATURE_NESTED'] == '1' and args[1] in (
                            'net-features', 'quic-features', 'media-features',
                            'coroutines',
                        ):
                            sys.exit(subprocess.call([os.environ['FEATURE_REAL_JUST'], *args]))
                        sys.exit(0)
                    if args[0] == 'tree':
                        if '--format' in args and '--no-default-features' not in args:
                            print(args[args.index('-p') + 1] + ' v1 [default,unsafe]')
                            print('crossbeam-epoch v1 []')
                        for crate in json.loads(os.environ['FEATURE_LEAKS']):
                            print(crate + ' v1.0.0')
                        features = args[args.index('--features') + 1].split(',') if '--features' in args else []
                        # The default features a contract pins, by package.
                        if '--no-default-features' not in args:
                            features += {'moq-watch': ['nvidia']}.get(args[args.index('-p') + 1], [])
                        for feature, crates in {
                            'openh264': ['openh264', 'openh264-sys2'], 'nvidia': ['kodecs-nvenc'],
                            'render': ['wgpu'], 'vpx': ['libvpx-native-sys'], 'capture': ['cpal'],
                        }.items():
                            if feature in features:
                                for crate in crates:
                                    print(crate + ' v1.0.0')
                    elif args[0] == 'nextest' and 'STORAGE_TRACE_DIR' in os.environ:
                        for name in ('model', 'log'):
                            (Path(os.environ['STORAGE_TRACE_DIR']) / name).write_text(name)
                    elif args[0] == 'rustc':
                        for arg in args:
                            if arg.startswith('mir='):
                                Path(arg[4:]).write_text('')
                    """)
                )
                stub.chmod(0o755)
            result = subprocess.run(
                [runner, "rs", recipe],
                cwd=ROOT,
                env=dict(
                    os.environ,
                    PATH=f"{scratch}:{os.environ['PATH']}",
                    FEATURE_CALLS=str(calls),
                    FEATURE_FAILURES=json.dumps(failures),
                    FEATURE_REAL_JUST=runner,
                    FEATURE_NESTED=str(int(nested)),
                    FEATURE_LEAKS=json.dumps(leaks),
                    LOCAL_SUPERVISED="1",
                    GITHUB_ACTIONS="false",
                    BASH_ENV="/dev/null",
                ),
                capture_output=True,
                text=True,
            )
            return result, [json.loads(line) for line in calls.read_text().splitlines()]

    def test_independent_checks_run_after_multiple_failures(self):
        passed, expected = self.run_features()
        self.assertEqual(passed.returncode, 0, passed.stderr)
        # Early, middle, and final failures must all survive subsequent successes.
        for failures in ([expected[0], expected[len(expected) // 2]], [expected[-1]]):
            with self.subTest(failures=failures):
                failed, calls = self.run_features(failures)
                self.assertNotEqual(failed.returncode, 0)
                self.assertEqual(calls, expected)
                summary = [line for line in failed.stderr.splitlines() if line.startswith("checks: failed: ")]
                self.assertEqual(len(summary), len(failures))
                for failure in failures:
                    self.assertTrue(any(" ".join(failure) in line for line in summary))

    def test_platform_tests_run_after_a_failure(self):
        for recipe in ("macos-test", "windows-test"):
            with self.subTest(recipe=recipe):
                passed, expected = self.run_features(recipe=recipe)
                self.assertEqual(passed.returncode, 0, passed.stderr)
                failed, calls = self.run_features([expected[0]], recipe=recipe)
                self.assertNotEqual(failed.returncode, 0)
                self.assertEqual(calls, expected)
                self.assertIn("checks: failed: " + " ".join(expected[0]), failed.stderr)

    def test_nested_feature_checks_continue_after_compile_failures(self):
        passed, expected = self.run_features(nested=True)
        self.assertEqual(passed.returncode, 0, passed.stderr)
        failures = []
        for package in ("kio", "moq-net", "kuic", "moq-crypto", "moq-video"):
            failures.append(
                next(call for call in expected if call[0] == "cargo" and call[1] != "tree" and package in call)
            )
        failed, calls = self.run_features(failures, nested=True)
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(calls, expected)
        summary = "\n".join(line for line in failed.stderr.splitlines() if line.startswith("checks: failed: "))
        for package in ("kio", "moq-net", "kuic", "moq-crypto", "moq-video"):
            self.assertIn(package, summary)
        self.assertIn("checks: just rs coroutines", failed.stdout)

    def test_dependency_contract_failures_do_not_hide_checks(self):
        passed, expected = self.run_features(nested=True)
        self.assertEqual(passed.returncode, 0, passed.stderr)
        failed, calls = self.run_features(nested=True, leaks=("cpal",))
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(calls, expected)
        self.assertIn("moq-video minimal unexpectedly contains cpal", failed.stderr)


RUST_TEST_GROUPS = ("rust-test", "rust-test-apps")


class NightlyTest(unittest.TestCase):
    def run_group(self, group, fail="", cwd=ROOT, real_cargo=False, **environment):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            calls = scratch / "calls"
            for command in ("just", "nix") if real_cargo else ("just", "cargo", "nix"):
                stub = scratch / command
                stub.write_text(
                    "#!/usr/bin/env bash\n"
                    'printf "%s %s\n" "${0##*/}" "$*" >> "$NIGHTLY_CALLS"\n'
                    # Nextest's bench profile writes a JUnit report with a case per filtered test,
                    # unless the test withholds the report or one test.
                    'if [[ ${NEXTEST_PROFILE:-} == bench && "$*" != "$NIGHTLY_NO_JUNIT" ]]; then\n'
                    '    mkdir -p "$CARGO_TARGET_DIR/nextest/bench"\n'
                    "    names=$(grep -oE 'test\\(=?[[:alnum:]_:]+\\)' <<<\"$*\" | sed -E 's/^test\\(=?//; s/\\)$//')\n"
                    "    for name in $names; do\n"
                    '        [[ $name == "${NIGHTLY_UNMATCHED:-}" ]] ||\n'
                    '            printf \'<testcase name="mod::%s" classname="crate"/>\' "$name"\n'
                    '    done > "$CARGO_TARGET_DIR/nextest/bench/junit.xml"\n'
                    '    printf "<testsuites/>" >> "$CARGO_TARGET_DIR/nextest/bench/junit.xml"\n'
                    "fi\n"
                    # NIGHTLY_FAIL_LIKE is a pattern, for a call whose scratch paths the test can't spell.
                    '[[ "$*" != "$NIGHTLY_FAIL" && ( -z ${NIGHTLY_FAIL_LIKE:-} || "$*" != $NIGHTLY_FAIL_LIKE ) ]]\n'
                )
                stub.chmod(0o755)
            # Apply the real gh filters to run and job fixtures.
            gh = scratch / "gh"
            gh.write_text(
                "#!/usr/bin/env bash\n"
                "data=$NIGHTLY_RUNS\n"
                "if [[ $1 == api ]]; then data=$BENCH_JOBS; fi\n"
                'if [[ $* == *"/runs/4/jobs"* ]]; then data=$SKIPPED_JOBS; fi\n'
                'if [[ $* == *"workflow weekly.yml"* ]]; then data=${WEEKLY_RUNS:-[]}; fi\n'
                "while [[ $1 != --jq ]]; do shift; done\n"
                'printf "%s" "$data" | jq -r "$2"\n'
            )
            gh.chmod(0o755)
            env = dict(
                os.environ,
                PATH=f"{scratch}:{os.environ['PATH']}",
                BENCH_JOB="io_uring benchmarks",
                BENCH_JOBS=json.dumps(
                    {
                        "jobs": [
                            {
                                "name": "Nightly (io_uring benchmarks)",
                                "steps": [{"name": "Run workload", "conclusion": "success"}],
                            }
                        ]
                    }
                ),
                BENCH_RESULTS=str(scratch / "results"),
                NIGHTLY_CALLS=str(calls),
                NIGHTLY_FAIL=fail,
                BASH_ENV="/dev/null",
                CARGO_TARGET_DIR=str(scratch / "target"),
                # Stubs measure nothing, so they need not wait for another session's benchmark.
                BENCH_LOCK_HELD="1",
            )
            for name in (
                "BENCH_BASE",
                "GITHUB_ACTIONS",
                "NEXTEST_PROFILE",
                "NIGHTLY_NO_JUNIT",
                "NIGHTLY_UNMATCHED",
                "NIGHTLY_FAIL_LIKE",
            ):
                env.pop(name, None)
            env.update(environment)
            result = subprocess.run(
                ["bash", ROOT / "sh/gh/nightly.sh", group], cwd=cwd, env=env, capture_output=True, text=True
            )
            raw = scratch / "results" / "raw"
            self.raw = sorted(path.name for path in raw.iterdir()) if raw.exists() else []
            lines = calls.read_text().splitlines() if calls.exists() else []
            # Each swole run's base, or "" unpaired, and its report path.
            self.swole = []
            for line in lines:
                args = shlex.split(line)
                if args[:2] == ["nix", "run"]:
                    options = args[args.index("bench") + 1 : args.index("--", args.index("bench"))]
                    base = options[0] if options[0] != "--report" else ""
                    self.swole.append((base, options[options.index("--report") + 1]))
            return result, lines

    def swole_cargo(self, calls):
        """The Cargo arguments of each swole run."""
        runs = []
        for call in calls:
            args = shlex.split(call)
            if args[:2] == ["nix", "run"]:
                runs.append(args[args.index("--", args.index("bench")) + 1 :])
        return runs

    def test_paired_base_is_the_last_weekly_run_of_the_group(self):
        # Nightly checks out shallowly, so the test builds the history it resolves against.
        with tempfile.TemporaryDirectory() as repo:
            git = [
                "git",
                "-C",
                repo,
                "-c",
                "user.name=nightly",
                "-c",
                "user.email=nightly@example.com",
                "-c",
                "commit.gpgsign=false",
            ]
            subprocess.run([*git, "init", "-q"], check=True)
            for message in ("parent", "head"):
                subprocess.run([*git, "commit", "-q", "--allow-empty", "-m", message], check=True)
            head, parent = (
                subprocess.run([*git, "rev-parse", revision], capture_output=True, text=True, check=True).stdout.strip()
                for revision in ("HEAD", "HEAD~1")
            )
            subprocess.run([*git, "update-ref", "refs/remotes/origin/main", head], check=True)
            # This run is the newest scheduled one; the previous run's commit is the base.
            title = {"displayTitle": "Nightly (weekly)"}
            runs = json.dumps(
                [{"databaseId": 2, "headSha": parent, **title}, {"databaseId": 1, "headSha": head, **title}]
            )
            result, _ = self.run_group(
                "rust-uring", cwd=repo, BENCH_BASE="previous-nightly", GITHUB_RUN_ID="2", NIGHTLY_RUNS=runs
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            # Each label pairs with the base and writes its own report.
            self.assertEqual(len(self.swole), 7)
            for base, path in self.swole:
                self.assertEqual(base, head)
                self.assertRegex(path, r"/results/swole/uring-\w+\.json$")
            # A newer run that only reached setup or ran a different group is ineligible,
            # and a batch, which runs no benchmark, is never searched.
            weekly = [
                {"databaseId": 5, "headSha": head, "displayTitle": "Nightly"},
                {"databaseId": 4, "headSha": head, **title},
                {"databaseId": 3, "headSha": parent, **title},
            ]
            skipped = {
                "jobs": [
                    {
                        "name": "bench / Nightly (io_uring benchmarks)",
                        "steps": [{"name": "Run workload", "conclusion": "skipped"}],
                    },
                    {
                        "name": "bench / Nightly (Rust bench targets)",
                        "steps": [{"name": "Run workload", "conclusion": "success"}],
                    },
                ]
            }
            result, _ = self.run_group(
                "rust-uring",
                cwd=repo,
                BENCH_BASE="previous-nightly",
                NIGHTLY_RUNS=json.dumps(weekly),
                SKIPPED_JOBS=json.dumps(skipped),
                BENCH_JOBS=json.dumps(
                    {
                        "jobs": [
                            {
                                "name": "bench / Nightly (io_uring benchmarks)",
                                "steps": [{"name": "Run workload", "conclusion": "success"}],
                            }
                        ]
                    }
                ),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual({base for base, _ in self.swole}, {parent})

            # The first weekly run pairs with the retired Weekly workflow's last.
            retired = json.dumps([{"databaseId": 3, "headSha": parent, "displayTitle": "Weekly"}])
            result, calls = self.run_group(
                "rust-gateways",
                cwd=repo,
                BENCH_BASE="previous-nightly",
                BENCH_JOB="Rust gateway benchmarks",
                NIGHTLY_RUNS="[]",
                WEEKLY_RUNS=retired,
                BENCH_JOBS=json.dumps(
                    {
                        "jobs": [
                            {
                                "name": "reports / Nightly (Rust gateway benchmarks)",
                                "steps": [{"name": "Run workload", "conclusion": "failure"}],
                            }
                        ]
                    }
                ),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual([base for base, _ in self.swole], [parent] * 5)
            self.assertEqual(
                self.swole_cargo(calls),
                [
                    ["--locked", "-p", "moq-hls", "--bench", "hls_export"],
                    ["--locked", "-p", "moq-srt", "--bench", "srt_gateway"],
                    ["--locked", "-p", "moq-webrtc", "--bench", "webrtc_gateway"],
                    ["--locked", "-p", "moq-rtmp", "--bench", "rtmp_gateway"],
                    ["--locked", "-p", "moq-rtsp", "--bench", "rtsp_ingest"],
                ],
            )
            # A named revision reaches swole as its commit.
            result, _ = self.run_group("rust-uring", cwd=repo, BENCH_BASE="HEAD~1")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual({base for base, _ in self.swole}, {parent})
            # In Actions, the job holds an OIDC token, so a base outside main's history never
            # builds, nor does one the checkout lacks, which a fetch could aim at origin/main.
            subprocess.run([*git, "checkout", "-q", "-b", "side", parent], check=True)
            subprocess.run([*git, "commit", "-q", "--allow-empty", "-m", "side"], check=True)
            subprocess.run([*git, "checkout", "-q", "-"], check=True)
            for outside in ("side", "+refs/heads/side:refs/remotes/origin/main"):
                result, calls = self.run_group("rust-uring", cwd=repo, BENCH_BASE=outside, GITHUB_ACTIONS="true")
                self.assertEqual(result.returncode, 1, outside)
                self.assertIn("not in origin/main's history", result.stderr)
                self.assertEqual(calls, [])
            result, _ = self.run_group("rust-uring", cwd=repo, BENCH_BASE="HEAD~1", GITHUB_ACTIONS="true")
            self.assertEqual(result.returncode, 0, result.stderr)
            # A local run pairs with any revision, as against a release branch.
            result, _ = self.run_group("rust-uring", cwd=repo, BENCH_BASE="side")
            self.assertEqual(result.returncode, 0, result.stderr)
            # Without a base, swole times this commit alone.
            result, _ = self.run_group("rust-uring", cwd=repo)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual({base for base, _ in self.swole}, {""})
            result, calls = self.run_group(
                "rust-uring",
                cwd=repo,
                BENCH_BASE="previous-nightly",
                GITHUB_RUN_ID="1",
                NIGHTLY_RUNS=json.dumps([{"databaseId": 1, "headSha": head, **title}]),
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("no previous scheduled benchmark", result.stderr)
            self.assertEqual(calls, [])
            # A failed pair times the head alone into the same report and lists the label as
            # unpaired, so the group still reports and the gate fails on it.
            with tempfile.TemporaryDirectory() as results:
                result, calls = self.run_group(
                    "rust-uring",
                    cwd=repo,
                    BENCH_BASE="HEAD~1",
                    BENCH_RESULTS=results,
                    NIGHTLY_FAIL_LIKE=f"* bench {parent} *udp_uring",
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((Path(results) / "unpaired").read_text(), f"{parent} uring-udp_uring failed\n")
            udp = [(base, path) for base, path in self.swole if path.endswith("/uring-udp_uring.json")]
            self.assertEqual([base for base, _ in udp], [parent, ""])
            self.assertEqual(udp[0][1], udp[1][1])
            self.assertTrue(calls[-1].startswith("just gh benchmark-report rust "), calls[-1])
            # A head that fails alone too fails the group, which then publishes no report.
            result, calls = self.run_group(
                "rust-uring", cwd=repo, BENCH_BASE="HEAD~1", NIGHTLY_FAIL_LIKE="* bench *udp_uring"
            )
            self.assertEqual(result.returncode, 1)
            self.assertFalse(any(call.startswith("just gh") for call in calls))

    def test_swole_library_and_runner_share_a_revision(self):
        # The flake's runner drives the benchmarks the Cargo-locked harness builds.
        lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
        library = {package["source"].rsplit("#", 1)[1] for package in lock["package"] if package["name"] == "swole"}
        nodes = json.loads((ROOT / "flake.lock").read_text())["nodes"]
        runner = nodes[nodes["root"]["inputs"]["swole"]]["locked"]["rev"]
        self.assertEqual(library, {runner})

    def pair_across_bump(
        self, new_harness, base_bench="swole::run()", head_bench="swole::run()", fails=False, table=False
    ):
        """Pair a base with a head whose swole moved from a `run` harness to `new_harness`, with real Cargo.

        With `table`, both pin swole as a table, which the base's can't be replaced in.
        Returns the base, the commit swole was given, and what nightly.sh recorded for the report.
        """
        with tempfile.TemporaryDirectory() as directory:

            def git(repo, *args):
                identity = ["-c", "user.name=n", "-c", "user.email=n@example.com", "-c", "commit.gpgsign=false"]
                return subprocess.run(
                    ["git", "-C", repo, *identity, *args], capture_output=True, text=True, check=True
                ).stdout.strip()

            def commit(repo, files):
                for path, text in files.items():
                    (repo / path).parent.mkdir(parents=True, exist_ok=True)
                    (repo / path).write_text(text)
                git(repo, "add", "-A")
                git(repo, "commit", "-q", "-m", "commit")
                return git(repo, "rev-parse", "HEAD")

            harness, repo, results = (Path(directory, name) for name in ("swole", "repo", "results"))
            revisions = []
            for path in (harness, repo):
                path.mkdir()
                git(path, "init", "-q")
            manifest = '[package]\nname = "swole"\nversion = "0.1.0"\nedition = "2021"\n'
            for source in ("pub fn run() {}\n", new_harness):
                revisions.append(commit(harness, {"Cargo.toml": manifest, "src/lib.rs": source}))
            commits = []
            for revision, bench in zip(revisions, (base_bench, head_bench)):
                pin = f'git = "file://{harness}"{{}}rev = "{revision}"'
                if table:
                    dependency = f"[workspace.dependencies.swole]\n{pin.format(chr(10))}\n"
                else:
                    dependency = f"[workspace.dependencies]\nswole = {{ {pin.format(', ')} }}\n"
                files = {
                    "Cargo.toml": '[workspace]\nresolver = "2"\nmembers = ["rs/*"]\n\n' + dependency,
                    "rs/moq-net/Cargo.toml": '[package]\nname = "moq-net"\nversion = "0.1.0"\nedition = "2021"\n\n'
                    "[features]\n_fuzz = []\n\n[dev-dependencies]\nswole.workspace = true\n\n"
                    '[[bench]]\nname = "session"\nharness = false\n',
                    "rs/moq-net/src/lib.rs": "",
                    "rs/moq-net/benches/session.rs": f"fn main() {{ {bench} }}\n",
                }
                for path, text in files.items():
                    (repo / path).parent.mkdir(parents=True, exist_ok=True)
                    (repo / path).write_text(text)
                subprocess.run(["cargo", "generate-lockfile"], cwd=repo, capture_output=True, check=True)
                commits.append(commit(repo, {}))
            base, _ = commits
            result, _ = self.run_group(
                "rust-session",
                cwd=repo,
                real_cargo=True,
                BENCH_BASE=base,
                BENCH_RESULTS=str(results),
                # The pair names its commit first; the head alone starts with `--report`.
                NIGHTLY_FAIL_LIKE="* bench [0-9a-f]*" if fails else "",
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(git(repo, "status", "--porcelain"), "")
            pair = self.swole[0][0]
            if not table:
                self.assertEqual(git(repo, "rev-parse", f"{pair}^"), base)
                self.assertEqual(git(repo, "diff", "--name-only", base, pair).split(), ["Cargo.lock", "Cargo.toml"])
                for path in ("Cargo.lock", "Cargo.toml"):
                    self.assertEqual(git(repo, "show", f"{pair}:{path}"), git(repo, "show", f"HEAD:{path}"))
            recorded = {
                name: (results / name).read_text() for name in ("rebuilt", "unpaired") if (results / name).exists()
            }
            return base, pair, recorded

    def test_a_base_with_another_swole_pairs_with_the_heads(self):
        base, pair, recorded = self.pair_across_bump("pub fn run() {}\npub fn more() {}\n")
        self.assertNotEqual(pair, base)
        self.assertEqual([side for side, _ in self.swole], [pair])
        self.assertEqual(recorded, {"rebuilt": f"{pair} {base}\n"})

    def test_only_a_base_the_bump_breaks_is_a_swole_mismatch(self):
        moved = "pub fn go() {}\n"
        base, pair, recorded = self.pair_across_bump(moved, head_bench="swole::go()", fails=True)
        self.assertEqual([side for side, _ in self.swole], [pair, ""])
        self.assertEqual(recorded["unpaired"], f"{base} net-session swole\n")
        # So is one that can't take the head's swole at all, which pairs with its own.
        base, pair, recorded = self.pair_across_bump(moved, head_bench="swole::go()", fails=True, table=True)
        self.assertEqual((pair, recorded), (base, {"unpaired": f"{base} net-session swole\n"}))
        # A base that compiles with the head's swole failed for another reason, as a panic.
        base, _, recorded = self.pair_across_bump("pub fn run() {}\npub fn more() {}\n", fails=True)
        self.assertEqual(recorded["unpaired"], f"{base} net-session failed\n")
        # So did one that never compiled, with its own swole either.
        base, _, recorded = self.pair_across_bump(
            moved, base_bench="swole::run(); gone()", head_bench="swole::go()", fails=True
        )
        self.assertEqual(recorded["unpaired"], f"{base} net-session failed\n")

    def test_only_a_pre_rename_base_takes_the_legacy_fuzz_feature(self):
        # Cargo rejects a feature its package lacks, and swole one neither side declares.
        with tempfile.TemporaryDirectory() as repo:
            git = [
                "git",
                "-C",
                repo,
                "-c",
                "user.name=n",
                "-c",
                "user.email=n@example.com",
                "-c",
                "commit.gpgsign=false",
            ]
            subprocess.run([*git, "init", "-q"], check=True)
            manifest = Path(repo) / "rs/kuic/Cargo.toml"
            manifest.parent.mkdir(parents=True)
            for feature in ("fuzz", "_fuzz"):
                manifest.write_text(f'[package]\nname = "kuic"\n\n[features]\n{feature} = []\n')
                subprocess.run([*git, "add", "-A"], check=True)
                subprocess.run([*git, "commit", "-q", "-m", feature], check=True)
            parent = subprocess.run([*git, "rev-parse", "HEAD~1"], capture_output=True, text=True).stdout.strip()

            def features(**environment):
                result, calls = self.run_group("rust-shared", cwd=repo, **environment)
                self.assertEqual(result.returncode, 0, result.stderr)
                return [run[run.index("--features") + 1] for run in self.swole_cargo(calls)]

            self.assertEqual(features(BENCH_BASE="HEAD~1"), ["moq-stats/bench,kuic/_fuzz,kuic/fuzz"])
            self.assertEqual(features(BENCH_BASE="HEAD"), ["moq-stats/bench,kuic/_fuzz"])
            self.assertEqual(features(), ["moq-stats/bench,kuic/_fuzz"])
            # The head timed alone after a failed pair takes only its own spelling.
            self.assertEqual(
                features(BENCH_BASE="HEAD~1", NIGHTLY_FAIL_LIKE=f"* bench {parent} *"),
                ["moq-stats/bench,kuic/_fuzz,kuic/fuzz", "moq-stats/bench,kuic/_fuzz"],
            )

    def test_simulated_relay_group_runs_relay_sim(self):
        result, calls = self.run_group("rust-relay-sim", BENCH_JOB="Simulated relay benchmarks")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([base for base, _ in self.swole], [""])
        self.assertEqual(
            self.swole_cargo(calls),
            [["--locked", "-p", "moq-relay", "--features", "test-support", "--bench", "relay_sim"]],
        )

    def test_paired_base_applies_only_to_rust_bench_groups(self):
        for group in ("js", "rust-test", "rust-test-apps", "bindings"):
            result, calls = self.run_group(group, BENCH_BASE="HEAD")
            self.assertEqual(result.returncode, 2, group)
            self.assertEqual(calls, [])

    def test_failed_js_benchmark_does_not_hide_later_work(self):
        result, calls = self.run_group("js", "js bench reader")
        self.assertEqual(result.returncode, 1)
        self.assertIn("just js bench frames", calls)
        self.assertEqual(
            calls[-4:],
            ["just js clock-bench", "just js room-bench", "just js auth-bench", "just js stats-bench"],
        )
        self.assertIn("failed: just js bench reader", result.stderr)

    def test_binding_runner_fails_without_its_report(self):
        # The stubs write no reports, so every runner fails the group, a crash included.
        result, calls = self.run_group("bindings", "py bench")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(calls[-1], "just cpp bench")
        self.assertIn("failed: just py bench", result.stderr)
        for runner in ("rust-ffi", "rust-net", "rust-background", "go", "python", "kotlin", "cpp"):
            self.assertIn(f"/{runner}.json", result.stderr)

    def test_bench_targets_share_one_invocation(self):
        result, calls = self.run_group("rust-bench")
        self.assertEqual(result.returncode, 0, result.stderr)
        # Running the input flake directly would ignore moq's binary cache.
        runner = next(shlex.split(line)[2] for line in calls if line.startswith("nix run "))
        self.assertEqual(runner, f"{ROOT}#swole")
        self.assertEqual(
            [run[:5] for run in self.swole_cargo(calls)],
            [
                ["--locked", "-p", "moq-net", "--features", "moq-net/_fuzz"],
                ["--locked", "-p", "kio", "--bench", "tasks"],
            ],
        )
        (net, _) = self.swole_cargo(calls)
        self.assertNotIn("session", net)
        self.assertNotIn("track", net)
        self.assertTrue(calls[-1].startswith("just gh benchmark-report rust "))
        result, calls = self.run_group("rust-shared")
        self.assertEqual(result.returncode, 0, result.stderr)
        (shared,) = self.swole_cargo(calls)
        for argument in ("http_idle", "worker_turns", "containers", "wire"):
            self.assertIn(argument, shared)
        self.assertIn("moq-stats/bench,kuic/_fuzz", shared)
        _, calls = self.run_group("rust-extra")
        self.assertIn("media_paths", self.swole_cargo(calls)[0])
        # swole finds a workspace of its own in the base's worktree only by an absolute path.
        _, calls = self.run_group("rust-standalone")
        manifests = [
            run[run.index("--manifest-path") + 1] for run in self.swole_cargo(calls) if "--manifest-path" in run
        ]
        self.assertEqual([Path(path).parent.name for path in manifests], ["qmux", "moq-auth"])
        self.assertTrue(all(Path(path).is_absolute() for path in manifests), manifests)

    def test_dev_shell_jobs_trust_the_nix_cache(self):
        # Without the flake's substituter, the dev shell builds uncached tools from
        # source and outlasts short jobs: the benchmark site timed out before publishing.
        # A self-hosted runner VM's own Nix already names the cache, as Queue relies on.
        workflows = ROOT / ".github/workflows"
        for path in (*workflows.glob("suite-*.yml"), workflows / "nightly.yml", workflows / "sizes.yml"):
            workflow = path.read_text()
            jobs = re.split(r"^  (?=[\w-]+:\n)", workflow.split("\njobs:\n", 1)[1], flags=re.M)
            for job in jobs:
                if "nix develop" in job and "runs-on: [self-hosted" not in job:
                    self.assertIn("uses: ./.github/actions/nix", job, job.splitlines()[0])

    def test_kani_matrix_matches_the_recipe(self):
        # A crate the recipe proves but the matrix omits never runs in Nightly; one the
        # matrix names but the recipe lacks fails its job as unknown.
        workflow = (ROOT / ".github/workflows/suite-kani.yml").read_text()
        matrix = re.search(r"^ +crate: \[(.+)\]$", workflow, re.M)
        self.assertIsNotNone(matrix)
        justfile = (ROOT / "rs/justfile").read_text()
        recipe = re.search(r"^ +crates=\((.+)\)$", justfile, re.M)
        self.assertIsNotNone(recipe)
        self.assertEqual([c.strip() for c in matrix[1].split(",")], recipe[1].split())
        # Each listed crate has its own `prove` arm, and no arm is left unlisted.
        body = justfile.split('\nkani crate="":\n', 1)[1].split("\n\n", 1)[0]
        arms = re.findall(r"^ +([\w-]+)\) ", body, re.M)
        self.assertEqual(sorted(arms), sorted(recipe[1].split()))

    def test_every_tla_leg_path_exists(self):
        # A leg naming a deleted config checks nothing and fails Nightly; an
        # exclusion naming one silently stops excluding.
        workflow = (ROOT / ".github/workflows/suite-tla.yml").read_text()
        paths = [p for line in re.findall(r"^ +paths: (.+)$", workflow, re.M) for p in line.strip('"').split()]
        self.assertTrue(paths)
        missing = [p for p in paths if not (ROOT / p.removeprefix(":!")).exists()]
        self.assertEqual(missing, [], "TLA+ matrix paths that no longer exist")

    def test_benchmark_tests_stay_out_of_cargo_bench(self):
        workflow = (ROOT / ".github/workflows/suite-bench.yml").read_text()
        for group in RUST_TEST_GROUPS:
            self.assertIn(f"recipe: gh nightly {group}\n", workflow)
            result, calls = self.run_group(group)
            self.assertEqual(result.returncode, 0, result.stderr)
            *runs, publish = calls
            # One release build per group, keeping its JUnit report, so the benchmarks
            # share the build and the report the publish step reads.
            self.assertEqual(runs, [call for call in runs if call.startswith("just rs bench-tests ")])
            self.assertEqual(len(runs), 1)
            self.assertEqual(self.raw, ["nextest-1.xml"])
            self.assertTrue(publish.startswith("just gh benchmark-report rust-test "), publish)

    def test_benchmark_test_without_its_report_fails(self):
        _, (run, _) = self.run_group("rust-test")
        result, calls = self.run_group("rust-test", NIGHTLY_NO_JUNIT=run.removeprefix("just "))
        self.assertEqual(result.returncode, 1)
        self.assertIn("no JUnit report from: just rs bench-tests", result.stderr)
        self.assertFalse(any(call.startswith("just gh") for call in calls))

    def test_benchmark_filter_that_runs_nothing_fails(self):
        # A test behind a feature the build lacks matches nothing, and nextest still passes.
        result, calls = self.run_group("rust-test", NIGHTLY_UNMATCHED="benchmark_feed_fetch_wakes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("no test ran for benchmark_feed_fetch_wakes", result.stderr)
        self.assertFalse(any(call.startswith("just gh") for call in calls))

    def test_every_nightly_benchmark_test_exists(self):
        # A filter naming a removed test matches nothing; this catches it without a build.
        named = set()
        for group in RUST_TEST_GROUPS:
            _, calls = self.run_group(group)
            for call in calls:
                named |= set(re.findall(r"test\(=?(?:\w+::)*(\w+)\)", call))
        self.assertTrue(named)
        sources = "".join(path.read_text() for path in (ROOT / "rs").glob("*/**/*.rs") if "/target/" not in str(path))
        # A filter can name one test or a module containing several benchmark cases.
        missing = {name for name in named if not re.search(rf"\b(?:fn|mod) {name}\b", sources)}
        self.assertEqual(missing, set(), "Nightly benchmark tests that no longer exist")

    def test_failed_release_build_does_not_hide_later_work(self):
        # One results directory for both runs, so the failing call names the same report.
        with tempfile.TemporaryDirectory() as results:
            _, calls = self.run_group("rust-bench", BENCH_RESULTS=results)
            build = next(call for call in calls if call.startswith("nix run") and "-p moq-net" in call)
            result, calls = self.run_group("rust-bench", build.removeprefix("nix "), BENCH_RESULTS=results)
        self.assertEqual(result.returncode, 1)
        # A failed group publishes no report, but every later target still runs.
        self.assertIn("-p kio --bench tasks", calls[-1])

    def test_unknown_group_fails_before_running_anything(self):
        result, calls = self.run_group("unknown")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(calls, [])


class FuzzTest(unittest.TestCase):
    def run_fuzz(self, *args):
        with tempfile.TemporaryDirectory() as directory:
            # Resolved, since fuzz.sh works from `git rev-parse`'s path (macOS's /var is a symlink).
            root = Path(directory).resolve()
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            script = root / "sh/rs/fuzz.sh"
            script.parent.mkdir(parents=True)
            shutil.copy(ROOT / "sh/rs/fuzz.sh", script)
            target = root / "fuzz/fuzz_targets/moq-net/lite.rs"
            target.parent.mkdir(parents=True)
            target.touch()
            corpus = root / "fuzz/corpus/lite"
            corpus.mkdir(parents=True)
            (corpus / "discovery").write_bytes(b"from the previous run")
            seeds = root / "fuzz/seeds/lite"
            seeds.mkdir(parents=True)
            (seeds / "generated").write_bytes(b"generated seed")
            (root / "Cargo.lock").write_text("root lockfile")
            (root / "fuzz/Cargo.lock").write_text("stale lockfile")
            binary = root / "bin"
            binary.mkdir()
            rustup = binary / "rustup"
            rustup.write_text(
                "#!/bin/sh\n"
                'if [ "$*" = "run nightly rustc --print sysroot" ]; then printf "%s\\n" "$FUZZ_SYSROOT"; fi\n'
            )
            rustup.chmod(0o755)
            cargo = binary / "cargo"
            cargo.write_text(
                '#!/bin/sh\nprintf "%s\\n" "$*" >>"$FUZZ_CALLS"\n'
                'printf "%s\\n" "$CARGO_TARGET_DIR" >"$FUZZ_TARGET_DIR"\n'
                'cp "$PWD/fuzz/Cargo.lock" "$FUZZ_LOCK" 2>/dev/null || true\n'
            )
            cargo.chmod(0o755)
            (binary / "cargo-fuzz").symlink_to(cargo)
            calls = root / "calls"
            env = dict(
                os.environ,
                PATH=f"{binary}:{os.environ['PATH']}",
                FUZZ_SYSROOT=str(root),
                FUZZ_CALLS=str(calls),
                FUZZ_TARGET_DIR=str(root / "target-dir"),
                FUZZ_LOCK=str(root / "lock"),
            )
            env.pop("CARGO_TARGET_DIR", None)
            result = subprocess.run(["bash", str(script), *args], cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual((corpus / "discovery").read_bytes(), b"from the previous run")
            self.assertEqual((seeds / "generated").read_bytes(), b"generated seed")
            if calls.exists():
                # The last cargo call is cargo-fuzz's: it saw the root lockfile and target directory.
                self.assertEqual((root / "lock").read_text(), "root lockfile")
                self.assertEqual((root / "target-dir").read_text().strip(), str(root / "target"))
            return result, calls.read_text().splitlines() if calls.exists() else []

    def test_run_keeps_discoveries_writable_and_seeds_separate(self):
        result, calls = self.run_fuzz("lite", "--", "-runs=2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            calls,
            [
                "run --locked -q --manifest-path rs/moq-net/Cargo.toml --features _fuzz --example fuzz-seeds -- "
                "fuzz/seeds",
                "fuzz run --fuzz-dir fuzz lite fuzz/corpus/lite fuzz/seeds/lite -- -runs=2",
            ],
        )

    def test_minimization_only_rewrites_the_evolved_corpus(self):
        result, calls = self.run_fuzz("--minimize", "lite")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, ["fuzz cmin --fuzz-dir fuzz lite fuzz/corpus/lite"])

    def test_every_shim_is_a_target_of_the_fuzz_package(self):
        # sh/rs/fuzz.sh finds a target by its shim; cargo-fuzz builds it by its `[[bin]]`.
        manifest = tomllib.loads((ROOT / "fuzz/Cargo.toml").read_text())
        bins = {(target["name"], (ROOT / "fuzz" / target["path"]).resolve()) for target in manifest["bin"]}
        shims = {(shim.stem, shim.resolve()) for shim in ROOT.glob("fuzz/fuzz_targets/*/*.rs")}
        self.assertGreater(len(shims), 1)
        self.assertEqual(bins, shims)

    def test_unknown_target_fails_before_running_cargo(self):
        result, calls = self.run_fuzz("missing")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls, [])


if __name__ == "__main__":
    parallel_tests.main(sys.modules[__name__])
