#!/usr/bin/env python3
"""Exercise paired builds with real Cargo diagnostics and target discovery."""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class Builds(unittest.TestCase):
    def test_base_builds_report_errors_and_distinguish_new_targets(self):
        (ROOT / ".tmp").mkdir(exist_ok=True)
        for base in (
            "broken",
            "existing",
            "glob",
            "new",
            "new-package",
            "spaced-features",
            "dependency-feature",
            "log-failure",
            "hangs",
        ):
            with self.subTest(base=base), tempfile.TemporaryDirectory(dir=ROOT / ".tmp") as directory:
                repo = Path(directory) / "repo"
                repo.mkdir()
                # A dependency outside the workspace, whose features the base build must keep.
                dependency = Path(directory) / "dep"
                (dependency / "src").mkdir(parents=True)
                (dependency / "Cargo.toml").write_text(
                    '[package]\nname="dep"\nversion="0.0.0"\nedition="2024"\n[features]\nloud=[]\n'
                )
                (dependency / "src/lib.rs").write_text('pub const LOUD: bool = cfg!(feature = "loud");\n')
                shutil.copytree(ROOT / "bench", repo / "bench", ignore=shutil.ignore_patterns("__pycache__"))
                # The fixture measures nothing, so it need not wait behind another
                # session's benchmark for the host lock.
                (repo / "bench/lock.sh").write_text("bench_lock() { :; }\n")
                (repo / ".cargo").mkdir()
                (repo / ".cargo/config.toml").touch()
                (repo / ".gitignore").write_text(".tmp/\ntarget/\n")
                (repo / "Cargo.toml").write_text('[workspace]\nmembers=["rs/moq-relay"]\nresolver="3"\n')
                package = repo / "rs/moq-relay"
                (package / "src").mkdir(parents=True)
                (package / "benches").mkdir()
                (package / "src/lib.rs").touch()
                manifest = (
                    '[package]\nname="moq-relay"\nversion="0.0.0"\nedition="2024"\n'
                    f'[dependencies]\ndep={{path="{dependency}"}}\n[features]\nfast=[]\n'
                )
                target = '[[bench]]\nname="catalog"\nharness=false\n'
                (package / "Cargo.toml").write_text(manifest + (target if base != "new" else ""))
                bench = package / "benches/catalog.rs"
                if base != "new":
                    bench.write_text(
                        'compile_error!("base catalog source failed");\n'
                        if base == "broken"
                        else 'fn main() { println!("base catalog ran"); loop { std::thread::park(); } }\n'
                        if base == "hangs"
                        # Names the features the base build kept.
                        else 'fn main() { println!("base catalog ran{}{}", if cfg!(feature = "fast") { " fast" }'
                        ' else { "" }, if dep::LOUD { " loud" } else { "" }); }\n'
                    )
                env = dict(
                    os.environ,
                    CARGO_TARGET_DIR=str(repo / "target"),
                    BENCH_BASE="HEAD",
                    BENCH_CRITERION_IDLE_SECONDS="2",
                )
                for key in ("BENCH_ARTIFACTS", "BENCH_RUNS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
                    env.pop(key, None)

                def run(*args):
                    result = subprocess.run(args, cwd=repo, env=env, text=True, capture_output=True)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    return result

                run("cargo", "generate-lockfile")
                run("git", "init", "-q", "-b", "main")
                run("git", "add", ".")
                run(
                    "git",
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "base",
                )
                (package / "Cargo.toml").write_text(manifest + target)
                bench.write_text('fn main() { println!("current catalog ran"); }\n')
                args = ["-p", "moq-relay", "--bench", "catalog"]
                if base == "glob":
                    # A package pattern selects whatever the base has, and its bench targets.
                    args = ["-p", "moq-rel*", "--bench", "catalog"]
                elif base == "dependency-feature":
                    # Not a workspace package, so not one the base lacks.
                    args = ["-p", "moq-relay", "--features", "dep/loud", "--bench", "catalog"]
                elif base in ("new-package", "spaced-features"):
                    # A package the base lacks: naming it, or one of its features, would fail the base's whole build.
                    added = repo / "rs/moq-e2ee"
                    (added / "src").mkdir(parents=True)
                    (added / "benches").mkdir()
                    (added / "src/lib.rs").touch()
                    (added / "Cargo.toml").write_text(
                        '[package]\nname="moq-e2ee"\nversion="0.0.0"\nedition="2024"\n'
                        '[features]\nextra=[]\n[[bench]]\nname="protect"\nharness=false\n'
                    )
                    (added / "benches/protect.rs").write_text('fn main() { println!("current protect ran"); }\n')
                    members = '["rs/moq-relay", "rs/moq-e2ee"]'
                    (repo / "Cargo.toml").write_text(f'[workspace]\nmembers={members}\nresolver="3"\n')
                    run("cargo", "generate-lockfile")
                    # Cargo splits features on whitespace too, so `fast` survives beside the dropped one.
                    features = "moq-e2ee/extra" if base == "new-package" else "fast moq-e2ee/extra"
                    args = ["-p", "moq-relay", "-p", "moq-e2ee", "--features", features]
                    args += ["--bench", "catalog", "--bench", "protect"]
                if base == "log-failure":
                    tools = repo / ".tmp/tools"
                    tools.mkdir(parents=True)
                    tee = tools / "tee"
                    tee.write_text(
                        "#!/usr/bin/env bash\n"
                        "if [[ $1 == */base-build.log ]]; then cat; exit 1; fi\n"
                        f'exec {shutil.which("tee")} "$@"\n'
                    )
                    tee.chmod(0o755)
                    env["PATH"] = str(tools) + os.pathsep + env["PATH"]
                result = run("bash", "bench/run.sh", "--criterion", *args)
                (evidence,) = (repo / ".tmp/bench").glob("run.*")
                log = (evidence / "base-build.log").read_text() if base != "log-failure" else ""
                report = json.loads((evidence / "paired.json").read_text())
                self.assertIn("current catalog ran", result.stdout)
                self.assertIn(str(evidence / "base-build.log"), result.stdout)
                if base == "broken":
                    self.assertIn("base catalog source failed", result.stderr)
                    self.assertIn("base catalog source failed", log)
                    self.assertEqual(
                        report["unavailable"], [{"target": "moq-relay/catalog", "reason": "base build failed"}]
                    )
                    self.assertEqual((evidence / "criterion-base.targets").read_text(), "")
                elif base == "hangs":
                    # The silent base is killed and marked unavailable; the current run still reports.
                    self.assertIn("moq-relay/catalog hung: no output for 2s after: base catalog ran", result.stderr)
                    self.assertEqual(
                        report["unavailable"], [{"target": "moq-relay/catalog", "reason": "base run failed"}]
                    )
                else:
                    self.assertEqual(report["unavailable"], [])
                    self.assertEqual("base catalog ran" in result.stdout, base != "new")
                if base in ("new-package", "spaced-features"):
                    self.assertIn("current protect ran", result.stdout)
                self.assertEqual("base catalog ran fast" in result.stdout, base == "spaced-features")
                self.assertEqual("base catalog ran loud" in result.stdout, base == "dependency-feature")
                if base == "log-failure":
                    self.assertIn("Failed to write base build log:", result.stderr)
                    self.assertNotEqual((evidence / "criterion-base.targets").read_text(), "")
                self.assertEqual(len(run("git", "worktree", "list", "--porcelain").stdout.split("worktree ")) - 1, 1)

    def test_base_rejects_a_package_it_cannot_match(self):
        # A version or URL spec would match no base name, so its existing benches would pass as new.
        for args in (["-p", "moq-relay@0.0.0"], ["--package=moq-relay"], ["-pmoq-relay"]):
            with self.subTest(args=args):
                result = subprocess.run(
                    ["bash", "bench/run.sh", "--criterion", *args],
                    cwd=ROOT,
                    env=dict(os.environ, BENCH_BASE="HEAD"),
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("takes a package as -p NAME or a glob", result.stderr)


if __name__ == "__main__":
    unittest.main()
