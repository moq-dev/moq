"""Verify which cargo-semver-checks failures sh/api-diff/reexports.py reads as re-exports from another crate."""

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("reexports.py")
SPEC = importlib.util.spec_from_file_location("api_diff_reexports", SCRIPT)
reexports = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(reexports)


class Doc:
    """A rustdoc JSON document for a crate named `moq_tokio`, built item by item."""

    def __init__(self):
        self.index, self.paths = {}, {}
        self.root = self.module("moq_tokio")

    def add(self, name, inner, parent=None):
        id = len(self.index) + len(self.paths) + 1
        self.index[str(id)] = {"name": name, "inner": inner}
        if parent is not None:
            self.index[str(parent)]["inner"]["module"]["items"].append(id)
        return id

    def module(self, name, parent=None):
        id = self.add(name, {"module": {"items": []}}, parent)
        self.paths[str(id)] = {"crate_id": 0, "kind": "module"}
        return id

    def local(self, name, kind, parent):
        id = self.add(name, {kind: {}}, parent)
        self.paths[str(id)] = {"crate_id": 0, "kind": kind}
        return id

    def foreign(self, kind):
        id = len(self.index) + len(self.paths) + 1
        self.paths[str(id)] = {"crate_id": 3, "kind": kind}
        return id

    def use(self, parent, name, target, glob=False):
        return self.add(None, {"use": {"source": "x", "name": name, "id": target, "is_glob": glob}}, parent)

    def json(self):
        return {"root": self.root, "index": self.index, "paths": self.paths}


def log(*failures):
    """A semver-checks log failing each `(lint, [item lines])`."""
    out = [
        "     Parsing moq-tokio v0.22.2 (baseline)",
        "    Checking moq-tokio v0.22.2 -> v0.22.0 (assume minor change)",
    ]
    for lint, items in failures:
        out += [f"--- failure {lint}: removed or renamed ---", "", "Description:", "x", "", "Failed in:"]
        out += [f"  {item}" for item in items]
        out.append("")
    out.append("     Summary semver requires new major version: 1 major and 0 minor checks failed")
    return "\n".join(out)


def at(kind, path):
    return f"{kind} {path}, previously in file /home/u/.cargo/registry/src/x/moq-tokio-0.22.2/src/tls.rs:42"


class Reexports(unittest.TestCase):
    def setUp(self):
        # moq_tokio::tls re-exports moq_crypto::tls::{Connect, parse_fingerprint}, as moq-tokio does.
        self.doc = Doc()
        self.tls = self.doc.module("tls", self.doc.root)
        self.doc.use(self.tls, "Connect", self.doc.foreign("struct"))
        self.doc.use(self.tls, "parse_fingerprint", self.doc.foreign("function"))

    def assert_reexported(self, text):
        self.assertEqual(reexports.problems(self.doc.json(), text), [])

    def assert_break(self, text):
        self.assertNotEqual(reexports.problems(self.doc.json(), text), [])

    def test_items_moved_to_another_crate_and_reexported_at_their_old_paths(self):
        self.assert_reexported(
            log(
                ("struct_missing", [at("struct", "moq_tokio::tls::Connect")]),
                ("function_missing", [at("function", "moq_tokio::tls::parse_fingerprint")]),
            )
        )

    def test_a_removed_item(self):
        self.assert_break(
            log(("struct_missing", [at("struct", "moq_tokio::tls::Connect"), at("struct", "moq_tokio::tls::Listen")]))
        )

    def test_an_item_reexported_at_another_path(self):
        self.assert_break(log(("struct_missing", [at("struct", "moq_tokio::Connect")])))

    def test_an_item_reexported_as_another_kind(self):
        self.assert_break(log(("enum_missing", [at("enum", "moq_tokio::tls::Connect")])))

    def test_a_member_level_failure_beside_a_move(self):
        self.assert_break(
            log(
                ("struct_missing", [at("struct", "moq_tokio::tls::Connect")]),
                ("inherent_method_missing", ["Connect::load, previously in file src/tls.rs:9"]),
            )
        )

    def test_a_log_naming_no_item(self):
        self.assert_break(log())
        self.assert_break(log(("struct_missing", [])))

    def test_a_local_item_reexported_at_the_old_path(self):
        # A local item is one semver-checks sees, so a failure naming its path is a real one.
        self.doc.use(self.doc.root, "Local", self.doc.local("Local", "struct", self.tls))
        self.assert_break(log(("struct_missing", [at("struct", "moq_tokio::Local")])))

    def test_items_under_a_reexported_module_of_another_crate(self):
        self.doc.use(self.doc.root, "provider", self.doc.foreign("module"))
        self.assert_reexported(log(("function_missing", [at("function", "moq_tokio::provider::provider::install")])))
        self.assert_break(log(("function_missing", [at("function", "moq_tokio::other::install")])))

    def test_a_lint_naming_only_the_item(self):
        # `pub_module_level_const_missing` prints `EPOCH in file ...`, with no path.
        clock = self.doc.module("clock", self.doc.root)
        self.doc.use(clock, "EPOCH", self.doc.foreign("constant"))
        self.assert_reexported(
            log(("pub_module_level_const_missing", ["EPOCH in file /x/moq-tokio-0.22.2/src/clock.rs:12"]))
        )
        self.assert_break(
            log(("pub_module_level_const_missing", ["LIMIT in file /x/moq-tokio-0.22.2/src/clock.rs:13"]))
        )
        self.assert_break(log(("pub_static_missing", ["EPOCH in file /x/moq-tokio-0.22.2/src/clock.rs:12"])))

    def test_another_crates_glob_covers_nothing(self):
        cli = self.doc.module("cli", self.doc.root)
        self.doc.use(cli, "cli", self.doc.foreign("module"), glob=True)
        self.assert_break(log(("struct_missing", [at("struct", "moq_tokio::cli::Deprecated")])))

    def test_reexports_through_a_local_module_reexported_elsewhere(self):
        # A private module holding the re-export, published through `pub use private::*` and
        # `pub use private as public`. rustdoc indexes a private module but leaves it out of `paths`.
        private = self.doc.add("private", {"module": {"items": []}})
        self.doc.use(private, "Deprecated", self.doc.foreign("struct"))
        self.doc.use(self.doc.root, "private", private, glob=True)
        self.doc.use(self.doc.root, "public", private)
        self.assert_reexported(
            log(
                (
                    "struct_missing",
                    [at("struct", "moq_tokio::Deprecated"), at("struct", "moq_tokio::public::Deprecated")],
                )
            )
        )

    def test_a_module_reexporting_itself_ends(self):
        self.doc.use(self.tls, "tls", self.tls)
        self.doc.use(self.tls, "all", self.tls, glob=True)
        self.assert_reexported(log(("struct_missing", [at("struct", "moq_tokio::tls::Connect")])))
        # Paths through the cycle are left out, which fails closed.
        self.assert_break(log(("struct_missing", [at("struct", "moq_tokio::tls::tls::Connect")])))

    def test_the_command_line(self):
        with tempfile.TemporaryDirectory() as tmp:
            doc, text = Path(tmp, "doc.json"), Path(tmp, "log")
            doc.write_text(json.dumps(self.doc.json()))
            for content, code in [
                (log(("struct_missing", [at("struct", "moq_tokio::tls::Connect")])), 0),
                (log(("struct_missing", [at("struct", "moq_tokio::tls::Listen")])), 1),
            ]:
                text.write_text(content)
                run = subprocess.run([sys.executable, SCRIPT, doc, text], capture_output=True, text=True)
                self.assertEqual(run.returncode, code, run.stderr)
            self.assertIn("moq_tokio::tls::Listen is not re-exported", run.stderr)


if __name__ == "__main__":
    unittest.main()
