#!/usr/bin/env python3
"""Tag reconciliation against a real origin and a fake crates.io, and the release that runs it."""

import contextlib
import http.server
import importlib.util
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("release_tags", ROOT / "sh/rs/release-tags.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def script(path, text):
    path.write_text(text)
    path.chmod(0o755)


class Registry(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.requests.append(self.path)
        status, body = 404, b""
        if self.server.failures:
            status = self.server.failures.pop()
        elif self.path in self.server.files:
            status, body = 200, self.server.files[self.path]
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class Base(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="release-tags-test-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        env = {
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "bot",
            "GIT_AUTHOR_EMAIL": "bot@example.com",
            "GIT_COMMITTER_NAME": "bot",
            "GIT_COMMITTER_EMAIL": "bot@example.com",
        }
        # A hook running this test exports GIT_DIR and friends, which would aim git at the real checkout.
        inherited = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        patch = mock.patch.dict(os.environ, inherited | env, clear=True)
        patch.start()
        self.addCleanup(patch.stop)


class Tags(Base):
    def setUp(self):
        super().setUp()
        self.origin = self.root / "origin.git"
        self.checkout = self.root / "checkout"
        subprocess.run(["git", "init", "--quiet", "--bare", self.origin], check=True)
        subprocess.run(["git", "init", "--quiet", self.checkout], check=True)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(self.checkout)
        self.git("remote", "add", "origin", str(self.origin))
        self.released = self.commit("release")
        self.head = self.commit("later")

        self.registry = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Registry)
        self.registry.files, self.registry.failures, self.registry.requests = {}, [], []
        threading.Thread(target=self.registry.serve_forever, args=(0.01,), daemon=True).start()
        self.addCleanup(self.registry.server_close)
        self.addCleanup(self.registry.shutdown)
        url = f"http://127.0.0.1:{self.registry.server_port}"
        self.sleep = mock.Mock()
        for name, value in {"INDEX": url, "CRATES": f"{url}/crates", "time": mock.Mock(sleep=self.sleep)}.items():
            patch = mock.patch.object(module, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        self.members([("moq-net", "1.2.3", None)])

    def git(self, *args):
        return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, message):
        self.git("commit", "--quiet", "--allow-empty", "--message", message)
        return self.git("rev-parse", "HEAD")

    def members(self, crates):
        packages = [{"name": n, "version": v, "publish": p} for n, v, p in crates]
        (self.root / "metadata.json").write_text(json.dumps({"packages": packages}))
        script(self.bin / "cargo", f"#!/bin/sh\ncat {self.root}/metadata.json\n")

    def publish(self, crate, version, path, vcs):
        """Put a version on the registry whose package records `vcs`."""
        self.registry.files.setdefault(path, b"")
        self.registry.files[path] += json.dumps({"name": crate, "vers": version}).encode() + b"\n"
        files = {"Cargo.toml": b""}
        if vcs is not None:
            files[".cargo_vcs_info.json"] = json.dumps(vcs).encode()
        package = io.BytesIO()
        with tarfile.open(fileobj=package, mode="w:gz") as tar:
            for name, data in files.items():
                entry = tarfile.TarInfo(f"{crate}-{version}/{name}")
                entry.size = len(data)
                tar.addfile(entry, io.BytesIO(data))
        self.registry.files[f"/crates/{crate}/{crate}-{version}.crate"] = package.getvalue()

    def reject(self, times):
        """Have origin refuse the next pushes."""
        (self.origin / "rejections").write_text("x\n" * times)
        script(
            self.origin / "hooks/pre-receive",
            "#!/bin/sh\nif [ -s rejections ]; then sed -i.bak 1d rejections; echo unavailable >&2; exit 1; fi\n",
        )

    def reconcile(self, *targets):
        """Run the script, returning its exit message, if it failed."""
        with (
            mock.patch.object(sys, "argv", ["release-tags.py", *targets]),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            try:
                module.main()
            except SystemExit as error:
                return str(error.code)

    def tags(self):
        """The commit of each annotated tag on origin."""
        lines = self.git("ls-remote", "--tags", "origin").splitlines()
        refs = dict(reversed(line.split("\t")) for line in lines)
        return {ref[10:-3]: sha for ref, sha in refs.items() if ref.endswith("^{}")}

    def test_tagged_is_a_no_op(self):
        self.git("tag", "--annotate", "--message", "x", "moq-net-v1.2.3", self.released)
        self.git("push", "--quiet", "origin", "moq-net-v1.2.3")
        self.assertIsNone(self.reconcile())
        self.assertEqual(self.registry.requests, [])

    def test_missing_tag_points_at_the_published_commit(self):
        self.publish("moq-net", "1.2.3", "/mo/q-/moq-net", {"git": {"sha1": self.released}})
        self.assertIsNone(self.reconcile())
        self.assertNotEqual(self.released, self.head)
        self.assertEqual(self.tags(), {"moq-net-v1.2.3": self.released})
        self.assertEqual(self.git("tag"), "")

    def test_historical_versions(self):
        self.publish("moq-net", "1.0.0", "/mo/q-/moq-net", {"git": {"sha1": self.released}})
        self.publish("kio", "0.1.0", "/3/k/kio", {"git": {"sha1": self.head}})
        self.assertIsNone(self.reconcile("moq-net@1.0.0", "kio@0.1.0"))
        self.assertEqual(self.tags(), {"moq-net-v1.0.0": self.released, "kio-v0.1.0": self.head})

    def test_unverified_commit_is_refused_without_holding_back_others(self):
        self.members([(name, "1.0.0", None) for name in ("none", "gone", "dirt", "good")])
        for name, vcs in {
            "none": None,
            "gone": {"git": {"sha1": "1" * 40}},
            "dirt": {"git": {"sha1": self.released, "dirty": True}},
            "good": {"git": {"sha1": self.released}},
        }.items():
            self.publish(name, "1.0.0", f"/{name[:2]}/{name[2:]}/{name}", vcs)
        why = self.reconcile()
        for reason in ("none-v1.0.0: its package records", "gone-v1.0.0: this checkout lacks", "dirt-v1.0.0: it was"):
            self.assertIn(reason, why)
        self.assertEqual(self.tags(), {"good-v1.0.0": self.released})
        self.assertEqual(self.sleep.call_count, 1)

    def test_transient_failures_are_retried(self):
        self.publish("moq-net", "1.2.3", "/mo/q-/moq-net", {"git": {"sha1": self.released}})
        self.registry.failures = [503]
        self.reject(1)
        self.assertIsNone(self.reconcile())
        self.assertEqual(self.tags(), {"moq-net-v1.2.3": self.released})
        self.assertEqual(self.sleep.call_count, 3)

    def test_exhausted_retries_fail(self):
        self.publish("moq-net", "1.2.3", "/mo/q-/moq-net", {"git": {"sha1": self.released}})
        self.reject(100)
        self.assertIn("unavailable", self.reconcile())
        self.assertEqual(self.tags(), {})
        self.assertEqual(self.sleep.call_count, len(module.DELAYS))

    def test_unreachable_origin_fails(self):
        self.git("remote", "set-url", "origin", str(self.root / "nowhere"))
        self.assertIn("moq-net-v1.2.3", self.reconcile())
        self.assertEqual(self.sleep.call_count, len(module.DELAYS))

    def test_unpublished_is_skipped(self):
        self.publish("moq-net", "1.2.2", "/mo/q-/moq-net", {"git": {"sha1": self.released}})
        self.members([("moq-net", "1.2.3", None), ("brand-new", "0.0.1", None), ("private", "1.0.0", [])])
        self.assertIsNone(self.reconcile())
        self.assertEqual(self.tags(), {})
        self.assertFalse([path for path in self.registry.requests if "private" in path])

    def test_a_version_the_index_lists_late_is_tagged(self):
        def catch_up(_):
            if self.sleep.call_count == 2:
                self.publish("moq-net", "1.2.3", "/mo/q-/moq-net", {"git": {"sha1": self.released}})

        self.sleep.side_effect = catch_up
        self.assertIsNone(self.reconcile())
        self.assertEqual(self.tags(), {"moq-net-v1.2.3": self.released})
        self.assertEqual(self.sleep.call_count, 2)

    def test_unpublished_target_fails(self):
        self.assertIn("no such version", self.reconcile("moq-net@9.9.9"))
        self.assertIn("Usage", self.reconcile("moq-net"))


class Release(Base):
    def release(self, publish=0, tags=0):
        log = self.root / "log"
        script(self.bin / "release-plz", f'#!/bin/sh\necho "$1" >>{log}\n[ "$1" = release-pr ] || exit {publish}\n')
        script(self.bin / "python3", f'#!/bin/sh\necho "$1" >>{log}\nexit {tags}\n')
        env = dict(os.environ, GITHUB_TOKEN="token")
        done = subprocess.run(["bash", "sh/rs/release.sh"], cwd=ROOT, env=env, capture_output=True)
        return done.returncode, log.read_text().split()

    def test_success_proposes_the_next_release(self):
        self.assertEqual(self.release(), (0, ["release", "sh/rs/release-tags.py", "release-pr"]))

    def test_failed_publish_still_tags(self):
        self.assertEqual(self.release(publish=3), (3, ["release", "sh/rs/release-tags.py"]))
        (self.root / "log").unlink()
        self.assertEqual(self.release(publish=3, tags=1), (3, ["release", "sh/rs/release-tags.py"]))

    def test_missing_tag_fails(self):
        self.assertEqual(self.release(tags=1), (1, ["release", "sh/rs/release-tags.py"]))


if __name__ == "__main__":
    unittest.main()
