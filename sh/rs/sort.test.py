"""Verify sh/rs/sort.sh hands cargo sort one clean directory per workspace crate."""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def write_script(path, body):
    path.write_text("#!/usr/bin/env bash\n" + body, newline="\n")
    path.chmod(0o755)


class SortTest(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        directory = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(directory.cleanup)
        self.scratch = Path(directory.name)
        self.metadata = self.scratch / "metadata"
        # Like native Windows jq: CRLF line endings unless --binary.
        write_script(
            self.scratch / "jq",
            "set -eo pipefail\n"
            f'real="{Path(shutil.which("jq")).as_posix()}"\n'
            "for arg; do\n"
            "    if [[ $arg == --binary || $arg == -b ]]; then\n"
            '        [[ $POSIX_JQ != 1 ]] || { echo "jq: Unknown option --binary" >&2; exit 2; }\n'
            '        exec "$real" "$@"\n'
            "    fi\n"
            "done\n"
            '[[ $POSIX_JQ == 1 ]] && exec "$real" "$@"\n'
            '"$real" "$@" | awk \'{printf "%s\\r\\n", $0}\'\n',
        )
        write_script(
            self.scratch / "cargo",
            'if [[ $1 == metadata ]]; then cat "$TEST_METADATA"; else printf "<%s>\\n" "$@"; fi\n',
        )

    def sort(self, *args, manifests, posix_jq=False):
        packages = [{"name": name, "manifest_path": path} for name, path in manifests]
        self.metadata.write_text(json.dumps({"packages": packages}))
        env = dict(
            os.environ,
            BASH_ENV=os.devnull,
            TEST_METADATA=self.metadata.as_posix(),
            POSIX_JQ="1" if posix_jq else "",
            PATH=f"{self.scratch}{os.pathsep}{os.environ['PATH']}",
        )
        result = subprocess.run(["bash", "sh/rs/sort.sh", *args], cwd=ROOT, env=env, capture_output=True, check=True)
        return result.stdout.decode().splitlines()

    def test_windows_paths_become_one_clean_argument_each(self):
        args = self.sort(
            "--check",
            manifests=[
                ("moq-net", r"C:\src\my moq\rs\moq-net\Cargo.toml"),
                ("workspace-hack", r"C:\src\my moq\rs\workspace-hack\Cargo.toml"),
                ("moq-relay", "C:/src/my moq/rs/moq-relay/Cargo.toml"),
            ],
        )
        self.assertEqual(
            args,
            [
                "<sort>",
                "<--check>",
                "<--no-format>",
                "<.>",
                r"<C:\src\my moq\rs\moq-net>",
                "<C:/src/my moq/rs/moq-relay>",
            ],
        )

    def test_unix_paths_keep_their_directories(self):
        args = self.sort(manifests=[("moq-net", "/work/moq/rs/moq-net/Cargo.toml")])
        self.assertEqual(args, ["<sort>", "<--no-format>", "<.>", "</work/moq/rs/moq-net>"])

    def test_posix_jq_rejecting_binary_option_still_sorts(self):
        args = self.sort(manifests=[("moq-net", "/work/moq/rs/moq-net/Cargo.toml")], posix_jq=True)
        self.assertEqual(args, ["<sort>", "<--no-format>", "<.>", "</work/moq/rs/moq-net>"])


if __name__ == "__main__":
    unittest.main()
