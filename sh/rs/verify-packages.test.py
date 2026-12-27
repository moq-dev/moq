#!/usr/bin/env python3
"""The release verification builds exactly the crate versions the registry lacks, siblings included."""

import functools
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if Path(self.translate_path(self.path)).is_dir():
            self.send_error(403)
        else:
            super().do_GET()

    def log_message(self, *_):
        pass


class VerifyPackages(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.tree = Path(temp.name) / "workspace"
        self.registry = Path(temp.name) / "registry"
        self.registry.mkdir()
        self.env = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
        self.env |= {"CARGO_HOME": str(Path(temp.name) / "cargo"), "CARGO_TARGET_DIR": str(self.tree / "target")}

        # Cargo and the script read one sparse index, so both see the same published versions.
        handler = functools.partial(Handler, directory=self.registry)
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.index = f"http://127.0.0.1:{server.server_port}"
        (self.registry / "config.json").write_text(json.dumps({"dl": self.index}))
        self.write(".cargo/config.toml", f'[registries.local]\nindex = "sparse+{self.index}/"\n')

        self.write("Cargo.toml", '[workspace]\nmembers = ["base", "dependent", "private"]\nresolver = "3"\n')
        self.crate("base", "pub fn added() {}\n")
        self.crate(
            "dependent",
            "pub fn call() { base::added() }\n",
            'base = { path = "../base", version = "0.2.0", registry = "local" }',
        )
        self.crate("private", "compile_error!();\n", registries=())
        subprocess.run(["cargo", "generate-lockfile"], cwd=self.tree, env=self.env, check=True, capture_output=True)

    def write(self, path, content):
        file = self.tree / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(content)

    def crate(self, name, source, dependency="", registries=("local",)):
        manifest = f'[package]\nname = "{name}"\nversion = "0.2.0"\nedition = "2024"\ndescription = "x"\n'
        manifest += f'license = "MIT OR Apache-2.0"\npublish = {json.dumps(registries)}\n[dependencies]\n{dependency}\n'
        self.write(f"{name}/Cargo.toml", manifest)
        self.write(f"{name}/src/lib.rs", source)
        self.write(f"{name}/LICENSE-APACHE", "Apache\n")
        self.write(f"{name}/LICENSE-MIT", "MIT\n")

    def publish(self, name, version):
        entry = {"name": name, "vers": version, "deps": [], "cksum": "0" * 64, "features": {}, "yanked": False}
        file = self.registry / name[:2] / name[2:4] / name
        file.parent.mkdir(parents=True, exist_ok=True)
        with file.open("a") as index:
            index.write(json.dumps(entry) + "\n")

    def verify(self):
        command = [sys.executable, str(ROOT / "sh/rs/verify-packages.py"), "--index", self.index]
        result = subprocess.run(command, cwd=self.tree, env=self.env, capture_output=True, text=True)
        built = {line.split()[1] for line in result.stderr.splitlines() if line.strip().startswith("Verifying ")}
        return result.returncode, built, result.stdout + result.stderr

    def test_unpublished_siblings_resolve_each_other(self):
        self.publish("base", "0.1.0")
        code, built, output = self.verify()
        self.assertEqual((code, built), (0, {"base", "dependent"}), output)

    def test_a_broken_tarball_fails(self):
        self.write("dependent/src/lib.rs", "pub fn call() { base::missing() }\n")
        code, _, output = self.verify()
        self.assertEqual(code, 1, output)
        self.assertIn("missing", output)

    def test_published_versions_are_skipped(self):
        self.publish("dependent", "0.2.0")
        code, built, output = self.verify()
        self.assertEqual((code, built), (0, {"base"}), output)

    def test_nothing_to_publish(self):
        self.publish("base", "0.2.0")
        self.publish("dependent", "0.2.0")
        code, built, output = self.verify()
        self.assertEqual((code, built), (0, set()), output)

    def test_an_index_error_is_not_an_unpublished_crate(self):
        (self.registry / "ba/se/base").mkdir(parents=True)
        code, built, output = self.verify()
        self.assertEqual((code, built), (1, set()), output)
        self.assertIn("returned 403 for base", output)

    def test_missing_license_fails_before_packaging(self):
        (self.tree / "base/LICENSE-MIT").unlink()
        code, built, output = self.verify()
        self.assertEqual((code, built), (1, set()), output)
        self.assertIn("base: missing regular LICENSE-MIT", output)


if __name__ == "__main__":
    unittest.main()
