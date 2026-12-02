"""Measure what a workflow run's release jobs uploaded, independently of release versions."""

import datetime as dt
import json
import re
import subprocess
import sys
import zlib
from pathlib import Path

# Each pattern must yield a shipping file, so a renamed or skipped release job fails loudly.
# Keep the Go static-library history keys when the coordinator supplies them.
# Android and iOS staticlibs are already measured inside Kotlin/Swift packages.
GO_TARGETS = {"x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"}
ARTIFACTS = [
    "go-lib-*",
    "libmoq-*",
    "moq-c-generated-*",
    "moq-cli-*",
    "moq-relay-*",
    "python-*",
    "kotlin-package",
    "swift-ffi-package",
]
# What a consumer downloads: archives, packages and the Go mirror's staticlibs.
# Bare binaries, .deb and .rpm repeat the archives; Go's .so and .dll ship inside the packages.
SHIPPING = (".tar.gz", ".zip", ".whl", ".aar", ".jar", ".a", ".lib")
# moq-ffi's shared library for every target, deflated as the jar, AAR and wheel store it, so
# one target's growth shows apart from the package that bundles several. Dart builds the two
# Apple x86_64 targets the shared build lacks.
NATIVE = (".so", ".dylib", ".dll")
NATIVE_ARTIFACTS = ["default-lib-*", "dart-lib-*"]
VERSION = re.compile(r"[-_]v?\d+\.\d+\.\d+")


def download(run, root):
    patterns = [
        arg
        for pattern in [*ARTIFACTS, *NATIVE_ARTIFACTS]
        for name in (pattern, f"check-{pattern}", f"publish-{pattern}")
        for arg in ("--pattern", name)
    ]
    subprocess.run(["gh", "run", "download", str(run), "--dir", str(root), *patterns], check=True)


def sizes(root):
    """Bytes per shipping file, keyed by artifact (which names the target) and versionless filename."""
    result = {}
    root = Path(root)

    def artifact_name(path):
        name = path.relative_to(root).parts[0]
        return name.removeprefix("check-").removeprefix("publish-")

    def files(pattern):
        for prefix in ("", "check-", "publish-"):
            yield from root.glob(f"{prefix}{pattern}/**/*")

    for pattern in ARTIFACTS:
        found = False
        paths = list(files(pattern))
        if pattern == "go-lib-*":
            paths.extend(
                path
                for path in files("default-lib-*")
                if artifact_name(path).removeprefix("default-lib-") in GO_TARGETS
            )
        for path in sorted(paths):
            if (
                not path.is_file()
                or not path.name.endswith(SHIPPING)
                or path.name.endswith(("-sources.jar", "-javadoc.jar"))
            ):
                continue
            artifact = artifact_name(path)
            if artifact.startswith("default-lib-"):
                artifact = artifact.replace("default-lib-", "go-lib-", 1)
            key = f"release/{artifact}/{VERSION.sub('', path.name)}"
            if key in result:
                raise ValueError(f"duplicate release artifact: {key}")
            result[key] = path.stat().st_size
            found = True
        if not found:
            raise ValueError(f"no shipping files for {pattern} under {root}")
    for pattern in NATIVE_ARTIFACTS:
        natives = sorted(path for path in files(pattern) if path.name.endswith(NATIVE))
        if not natives:
            raise ValueError(f"no moq-ffi shared libraries for {pattern} under {root}")
        for path in natives:
            key = f"release/{artifact_name(path)}/{path.name}.deflated"
            if key in result:
                raise ValueError(f"duplicate release artifact: {key}")
            result[key] = deflated(path)
    return result


def deflated(path):
    """Bytes of `path` deflated at zlib's default level, which zip packages use."""
    return len(zlib.compress(Path(path).read_bytes()))


def seconds(run):
    """Seconds each successful job spent in its Build steps; too noisy to alert on, so only recorded."""
    lines = subprocess.check_output(
        [
            "gh",
            "api",
            "--paginate",
            f"repos/{{owner}}/{{repo}}/actions/runs/{run}/jobs?per_page=100",
            "--jq",
            ".jobs[]",
        ],
        text=True,
    ).splitlines()
    result = {}
    for job in map(json.loads, lines):
        steps = [step for step in job["steps"] if step["name"].startswith("Build") and step["conclusion"] == "success"]
        if job["conclusion"] == "success" and steps:
            result[job["name"]] = sum(
                round(
                    (
                        dt.datetime.fromisoformat(step["completed_at"]) - dt.datetime.fromisoformat(step["started_at"])
                    ).total_seconds()
                )
                for step in steps
            )
    return result


if __name__ == "__main__":
    # `release.py LIBRARY...` reports each library's raw and deflated bytes.
    for arg in sys.argv[1:]:
        print(f"{Path(arg).stat().st_size:>12} {deflated(arg):>12}  {arg}")
