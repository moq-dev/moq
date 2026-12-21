#!/usr/bin/env python3
"""Exercise artifact selection, independent release gates, and build-free bindings."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "sh/gh/ffi.py"
ATTEMPT_1, ATTEMPT_2 = "2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z"


class Ffi(unittest.TestCase):
    def controlled_path(self):
        if os.name != "nt":
            utilities = [Path("/usr/bin"), Path("/bin")]
            for utility in ["bash", "dirname", "jq", "python3", "grep", "head", "sed", "mkdir", "rm", "cp"]:
                path = shutil.which(utility)
                if path:
                    utilities.append(Path(path).parent)
        else:
            utilities = [
                Path(os.environ["ProgramFiles"]) / "Git/usr/bin",
                Path(os.environ["ProgramFiles"]) / "Git/bin",
            ]
            jq = shutil.which("jq")
            if jq:
                utilities.append(Path(jq).parent)
        return os.pathsep.join([str(self.bin), *(str(path) for path in utilities if path.is_dir())])

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.env = dict(
            os.environ,
            BASH_ENV="/dev/null",
            PATH=os.pathsep.join([str(self.bin), os.environ["PATH"]]),
            GITHUB_OUTPUT=str(self.root / "output"),
            GH=str(self.bin / "gh.cmd") if os.name == "nt" else "gh",
            LIB_PREFIX="default",
            BUILD_TARGETS='["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"]',
            GITHUB_EVENT_NAME="workflow_run",
            UPSTREAM_NAME="Release FFI",
            UPSTREAM_RUN_ID="42",
            UPSTREAM_RUN_STARTED_AT=ATTEMPT_2,
            GITHUB_REPOSITORY="moq-dev/moq",
            TEST_ROOT=str(self.root),
        )
        # The native case asserts that only a cross build sets this linker.
        self.env.pop("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", None)
        self.env.pop("CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER", None)

    def tool(self, name, body):
        path = self.bin / name
        path.write_text("#!/usr/bin/env python3\n" + body)
        path.chmod(0o755)
        if os.name == "nt":
            (self.bin / f"{name}.cmd").write_text(f'@echo off\r\n"{sys.executable}" "%~dp0{name}" %*\r\n')

    def run_helper(self, *args, success=True):
        result = subprocess.run(
            [sys.executable, str(HELPER), *args], cwd=self.root, env=self.env, capture_output=True, text=True
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return (self.root / "output").read_text() if (self.root / "output").exists() else ""

    def test_select_and_stage_only_requested_targets(self):
        self.assertEqual(
            self.run_helper("pattern"), "pattern=default-lib-{x86_64-unknown-linux-gnu,aarch64-apple-darwin}\n"
        )
        for target in ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "aarch64-apple-ios"]:
            directory = self.root / f"libs-raw/default-lib-{target}"
            directory.mkdir(parents=True)
            (directory / "library").write_bytes(target.encode())
        self.run_helper("stage")
        self.assertEqual(
            sorted(p.name for p in (self.root / "libs").iterdir()), ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]
        )
        self.assertEqual((self.root / "libs/aarch64-apple-darwin/library").read_bytes(), b"aarch64-apple-darwin")
        self.assertTrue((self.root / "libs-raw/default-lib-aarch64-apple-ios/library").exists())

    def test_missing_target_fails_before_staging(self):
        directory = self.root / "libs-raw/default-lib-x86_64-unknown-linux-gnu"
        directory.mkdir(parents=True)
        (directory / "library").touch()
        self.run_helper("stage", success=False)
        self.assertFalse((self.root / "libs").exists())

    def test_invalid_selection_is_refused(self):
        for targets in ["[]", "{}", '["../outside"]', '["x86-linux","x86-linux"]', "[false]"]:
            with self.subTest(targets=targets):
                self.env["BUILD_TARGETS"] = targets
                self.run_helper("pattern", success=False)

    def test_single_target_pattern_has_no_brace_literal(self):
        self.env["BUILD_TARGETS"] = '["x86_64-unknown-linux-gnu"]'
        self.assertEqual(self.run_helper("pattern"), "pattern=default-lib-x86_64-unknown-linux-gnu\n")

    def test_single_artifact_download_is_staged_from_flat_layout(self):
        self.env["BUILD_TARGETS"] = '["x86_64-unknown-linux-gnu"]'
        raw = self.root / "libs-raw"
        raw.mkdir()
        (raw / "libmoq_ffi.a").write_bytes(b"native")
        self.run_helper("stage")
        self.assertEqual((self.root / "libs/x86_64-unknown-linux-gnu/libmoq_ffi.a").read_bytes(), b"native")

    def jobs(self, language, conclusion="success"):
        group, publisher = {
            "go": ("Release Go FFI", "Publish to Go module mirror"),
            "kotlin": ("Release Kotlin FFI", "Publish to maven.moq.dev"),
            "swift": ("Release Swift FFI", "Publish to Swift Package mirror"),
        }[language]
        return [{"name": f"{group} / {publisher}", "status": "completed", "conclusion": conclusion}]

    def gh(self, jobs):
        jobs = [dict(dict(run_attempt=2, started_at=ATTEMPT_2), **job) for job in jobs]
        (self.root / "jobs").write_text(json.dumps([{"jobs": jobs[:1]}, {"jobs": jobs[1:]}]))
        self.tool(
            "gh",
            """import os, pathlib, sys
assert sys.argv[1:] == ["api", "repos/moq-dev/moq/actions/runs/42/jobs?filter=all", "--paginate", "--slurp"]
root = pathlib.Path(os.environ["TEST_ROOT"])
(root / "queried").touch()
if os.environ.get("GH_FAIL"): sys.exit(1)
print((root / "jobs").read_text())
""",
        )

    def test_unrelated_failure_does_not_suppress_own_release(self):
        for language in ["go", "kotlin", "swift"]:
            with self.subTest(language=language):
                (self.root / "output").unlink(missing_ok=True)
                jobs = self.jobs(language) + [
                    {"name": "Another language / Build", "status": "completed", "conclusion": "failure"},
                    {
                        "name": self.jobs(language)[0]["name"].split(" / ")[0] + " / Publish dry-run",
                        "status": "completed",
                        "conclusion": "skipped",
                    },
                ]
                self.gh(jobs)
                self.assertEqual(self.run_helper("completed", language), "ready=true\n")

    def test_own_failure_or_incomplete_job_prevents_release(self):
        for jobs in [
            self.jobs("go", "failure"),
            self.jobs("go") + [{"name": "Release Go FFI / Package", "status": "in_progress", "conclusion": None}],
            self.jobs("go") + [{"name": "Release Go FFI / Package", "status": "completed", "conclusion": "failure"}],
        ]:
            with self.subTest(jobs=jobs):
                (self.root / "output").unlink(missing_ok=True)
                self.gh(jobs)
                self.assertEqual(self.run_helper("completed", "go"), "ready=false\n")

    def test_partial_reruns_use_the_latest_execution_of_each_own_job(self):
        for old, new, ready in [("failure", "success", "true"), ("success", "failure", "false")]:
            (self.root / "output").unlink(missing_ok=True)
            self.gh(
                [
                    dict(self.jobs("go", old)[0], run_attempt=1, started_at=ATTEMPT_1),
                    dict(self.jobs("go", new)[0], run_attempt=2),
                ]
            )
            self.assertEqual(self.run_helper("completed", "go"), f"ready={ready}\n")

    def test_publisher_copied_from_an_earlier_attempt_does_not_release_again(self):
        # Attempt 1 published Go and failed Kotlin, so Go's wrapper already ran.
        # A newer tag may have published since; rerunning only Kotlin must not
        # re-cut Go's wrapper from this older tag. GitHub copies the successful
        # job into attempt 2 with its original start time.
        go, kotlin = self.jobs("go")[0], self.jobs("kotlin")[0]
        self.gh(
            [
                dict(go, run_attempt=1, started_at=ATTEMPT_1),
                dict(go, run_attempt=2, started_at=ATTEMPT_1),
                dict(kotlin, run_attempt=1, started_at=ATTEMPT_1, conclusion="failure"),
                kotlin,
            ]
        )
        self.assertEqual(self.run_helper("completed", "go"), "ready=false\n")
        (self.root / "output").unlink()
        self.assertEqual(self.run_helper("completed", "kotlin"), "ready=true\n")

    def test_missing_publisher_and_api_error_fail_loudly(self):
        self.gh(self.jobs("swift"))
        self.run_helper("completed", "go", success=False)
        self.env["GH_FAIL"] = "1"
        self.run_helper("completed", "swift", success=False)

    def test_direct_trigger_needs_no_api(self):
        self.env.update(GITHUB_EVENT_NAME="push", UPSTREAM_NAME="")
        self.assertEqual(self.run_helper("completed", "go"), "ready=true\n")
        self.assertFalse((self.root / "queried").exists())

    def test_native_and_cross_builds_stage_the_selected_artifacts(self):
        # A native request must share host units, even when --target was
        # explicitly passed to the packager. A cross request must keep its
        # triple and linker.
        # An NDK, found through `cargo ndk-env`, whose tools report an Android
        # library carrying its C++ runtime.
        ndk = self.root / "ndk/bin"
        ndk.mkdir(parents=True)
        for name in ["llvm-nm", "llvm-readelf"]:
            (ndk / name).write_text("#!/bin/sh\n")
            (ndk / name).chmod(0o755)
        for host, target, configured, mingw in [
            ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-gnu", False, False),
            ("aarch64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", False, False),
            ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", False, False),
            ("x86_64-unknown-linux-gnu", "aarch64-linux-android", False, False),
            ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-gnu", False, True),
            # A native gcc must not be accepted as a cross MinGW linker.
            ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-gnu", False, "missing"),
            ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-gnu", True, False),
            ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-gnu", "wrong", False),
        ]:
            with self.subTest(host=host, target=target):
                for compiler in ["x86_64-w64-mingw32-gcc", "gcc"]:
                    for suffix in ["", ".cmd"]:
                        (self.bin / f"{compiler}{suffix}").unlink(missing_ok=True)
                if mingw is True:
                    self.tool("x86_64-w64-mingw32-gcc", "pass\n")
                elif mingw == "missing":
                    self.tool("gcc", "pass\n")
                payload = f"{host}:{target}".encode()
                self.env["BUILD_ID"] = payload.decode()
                self.env["CONFIGURED_TARGET"] = (
                    "aarch64-unknown-linux-gnu" if configured == "wrong" else host if configured else ""
                )
                if configured:
                    default_library = self.root / "target/release/libmoq_ffi.so"
                    default_library.parent.mkdir(parents=True, exist_ok=True)
                    default_library.write_bytes(b"stale default")
                # Packaging the native host also generates bindings. Only the
                # library lookup matters here; no generator needs to execute.
                self.tool("rustc", f'print("host: {host}")\n')
                self.tool("rustup", "pass\n")
                self.tool(
                    "cargo",
                    """import json, os, pathlib, sys
root = pathlib.Path(os.environ["TEST_ROOT"])
args = sys.argv[1:]
ndk = args[0] == "ndk"
if ndk:
    target = args[args.index("--target") + 1]
    args = args[args.index("--") + 1:] + ["--target", target]
if args[0] == "ndk-env":
    print(json.dumps({"CLANG_PATH": str(root / "ndk/bin/clang")}))
elif args[0] == "metadata":
    print(json.dumps({"target_directory": str(root / "target")}, separators=(",", ":")))
elif args[0] == "build-ffi":
    target = args[args.index("--target") + 1] if "--target" in args else None
    (root / "build").write_text(json.dumps({
        "target": target, "args": args,
        "linker": os.environ.get("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER"),
        "windows_linker": os.environ.get("CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"),
    }))
    directory = pathlib.Path(args[args.index("--target-dir") + 1])
    effective = target or os.environ.get("CONFIGURED_TARGET")
    if effective: directory /= effective
    directory /= "release"
    directory.mkdir(parents=True, exist_ok=True)
    for name in ["libmoq_ffi.so", "libmoq_ffi.a"]:
        (directory / name).write_bytes(os.environ["BUILD_ID"].encode())
    if effective and effective.endswith("-windows-gnu"):
        (directory / "moq_ffi.dll").write_bytes(os.environ["BUILD_ID"].encode())
    if not ndk:
        filenames = [directory / "libmoq_ffi.so", directory / "libmoq_ffi.a"]
        if effective and effective.endswith("-windows-gnu"):
            filenames.append(directory / "moq_ffi.dll")
        print(json.dumps({"reason": "compiler-artifact", "target": {"name": "moq_ffi"},
                          "filenames": [str(path) for path in filenames]}))
elif args[0] == "run":
    assert pathlib.Path(args[args.index("--library") + 1]).read_bytes() == os.environ["BUILD_ID"].encode()
else: raise AssertionError(args)
""",
                )
                for generator in ["uniffi-bindgen-go", "uniffi-bindgen-cpp"]:
                    self.tool(generator, "pass\n")
                self.tool(
                    "cargo-about",
                    """import os, pathlib, sys
args = sys.argv[1:]
assert args[args.index("--target") + 1] == os.environ["NOTICES_TARGET"], args
pathlib.Path(args[args.index("--output-file") + 1]).write_text("Third-party notices\\n")
""",
                )
                self.env["NOTICES_TARGET"] = target
                args = [
                    "bash",
                    str(ROOT / "rs/moq-ffi/build.sh"),
                    "--target",
                    target,
                    "--version",
                    "1.2.3",
                    "--output",
                    str(self.root / "dist"),
                ]
                env = self.env if mingw != "missing" else dict(self.env, PATH=self.controlled_path())
                result = subprocess.run(args, env=env, cwd=self.root, capture_output=True, text=True)
                if mingw == "missing":
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("needs a MinGW gcc linker", result.stderr)
                    continue
                if configured == "wrong":
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("does not match the requested target", result.stderr)
                    continue
                self.assertEqual(result.returncode, 0, result.stderr)
                built = json.loads((self.root / "build").read_text())
                self.assertEqual(built["target"], target if target != host else None)
                self.assertEqual(
                    built["linker"],
                    "aarch64-linux-gnu-gcc" if target == "aarch64-unknown-linux-gnu" and target != host else None,
                )
                self.assertEqual(
                    built["windows_linker"],
                    "x86_64-w64-mingw32-gcc" if target == "x86_64-pc-windows-gnu" and target != host else None,
                )
                self.assertEqual(
                    built["args"][built["args"].index("--target-dir") + 1].replace("\\", "/"),
                    str(self.root / "target").replace("\\", "/"),
                )
                staged = self.root / f"dist/moq-ffi-1.2.3-{target}/lib"
                self.assertEqual((staged / "THIRD-PARTY-NOTICES").read_text(), "Third-party notices\n")
                if target.endswith("-windows-gnu"):
                    self.assertEqual((staged / "libmoq_ffi.a").read_bytes(), payload)
                elif not target.endswith("-android"):
                    self.assertEqual((staged / "libmoq_ffi.a").read_bytes(), payload)
                    self.assertEqual((staged / "libmoq_ffi.so").read_bytes(), payload)

    def test_bindings_from_existing_library_never_build_moq_ffi(self):
        library = self.root / "libmoq_ffi.so"
        library.write_bytes(b"metadata")
        self.tool(
            "cargo",
            """import json, os, pathlib, sys
root = pathlib.Path(os.environ["TEST_ROOT"])
with (root / "calls").open("a") as log: log.write(json.dumps(sys.argv[1:]) + "\\n")
if sys.argv[1] == "metadata": print(json.dumps({"target_directory": str(root / "target")}, separators=(",", ":")))
elif sys.argv[1] == "run":
    assert sys.argv[sys.argv.index("--library") + 1] == str(root / "libmoq_ffi.so")
    pathlib.Path(sys.argv[sys.argv.index("--out-dir") + 1]).mkdir(parents=True)
else: raise AssertionError("unexpected native build")
""",
        )
        self.tool("rustc", 'print("host: x86_64-unknown-linux-gnu")\n')
        for tool in ["uniffi-bindgen-go", "uniffi-bindgen-cpp"]:
            self.tool(
                tool,
                """import os, pathlib, sys
assert sys.argv[sys.argv.index("--library") + 1] == str(pathlib.Path(os.environ["TEST_ROOT"]) / "libmoq_ffi.so")
pathlib.Path(sys.argv[sys.argv.index("--out-dir") + 1]).mkdir(parents=True)
""",
            )
        args = [
            "bash",
            str(ROOT / "rs/moq-ffi/build.sh"),
            "--bindings-only",
            "--library",
            str(library),
            "--version",
            "1.2.3",
            "--output",
            str(self.root / "dist"),
        ]
        result = subprocess.run(args, env=self.env, cwd=self.root, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [json.loads(line) for line in (self.root / "calls").read_text().splitlines()]
        self.assertEqual([call[0] for call in calls], ["metadata", "run", "run", "run"])
        self.assertEqual(
            sorted(p.name for p in (self.root / "dist/bindings").iterdir()),
            ["cpp", "go", "kotlin", "python", "swift"],
        )
        for suffix in [["--library", str(library)], ["--bindings-only", "--library", str(self.root / "missing")]]:
            result = subprocess.run(
                ["bash", str(ROOT / "rs/moq-ffi/build.sh"), *suffix],
                env=self.env,
                cwd=self.root,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("requires --bindings-only and an existing library", result.stderr)


if __name__ == "__main__":
    unittest.main()
