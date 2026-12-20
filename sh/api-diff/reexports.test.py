"""Verify how sh/api-diff/reexports.py settles items a crate moved to another crate and re-exports."""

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


CRATES = {"3": {"name": "moq_crypto"}, "4": {"name": "kixel_net"}}


class Doc:
    """A rustdoc JSON document for the crate `name`, built item by item."""

    def __init__(self, name="moq_tokio"):
        self.name = name
        self.index, self.paths = {}, {}
        self.root = self.module(name)

    def add(self, name, inner, parent=None, visibility="public"):
        id = len(self.index) + len(self.paths) + 1
        self.index[str(id)] = {"id": id, "name": name, "visibility": visibility, "inner": inner}
        if parent is not None:
            self.index[str(parent)]["inner"]["module"]["items"].append(id)
        return id

    def module(self, name, parent=None, visibility="public"):
        id = self.add(name, {"module": {"is_crate": parent is None, "items": []}}, parent, visibility)
        if visibility == "public":
            self.paths[str(id)] = {"crate_id": 0, "path": [self.name, name], "kind": "module"}
        return id

    def local(self, name, kind, parent, path=None):
        id = self.add(name, {kind: {}}, parent)
        self.paths[str(id)] = {"crate_id": 0, "path": path or [self.name, name], "kind": kind}
        return id

    def foreign(self, kind, path=None, crate="3"):
        id = len(self.index) + len(self.paths) + 1
        self.paths[str(id)] = {"crate_id": int(crate), "path": path or ["moq_crypto", "x"], "kind": kind}
        return id

    def use(self, parent, name, target, glob=False):
        return self.add(None, {"use": {"source": "x", "name": name, "id": target, "is_glob": glob}}, parent)

    def json(self):
        return {"root": self.root, "index": self.index, "paths": self.paths, "external_crates": CRATES}


def log(*failures):
    """A semver-checks log failing each `(lint, [item lines])`."""
    out = [
        "     Parsing moq-tokio v0.22.2 (baseline)",
        "    Checking moq-tokio v0.22.2 -> v0.22.0 (assume minor change)",
    ]
    for lint, items in failures:
        level, _, lint = lint.rpartition(" ")
        out += [f"--- {level or 'failure'} {lint}: removed or renamed ---", "", "Description:", "x", "", "Failed in:"]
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
        self.assertEqual(reexports.sources(self.doc.json(), text)[1], [])

    def assert_break(self, text):
        self.assertNotEqual(reexports.sources(self.doc.json(), text)[1], [])

    def test_items_moved_to_another_crate_and_reexported_at_their_old_paths(self):
        self.doc.use(self.doc.root, "Path", self.doc.foreign("struct", crate="4"))
        text = log(
            ("struct_missing", [at("struct", "moq_tokio::tls::Connect"), at("struct", "moq_tokio::Path")]),
            ("function_missing", [at("function", "moq_tokio::tls::parse_fingerprint")]),
        )
        self.assertEqual(reexports.sources(self.doc.json(), text), (["kixel_net", "moq_crypto"], []))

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

    def test_any_failure_header_counts(self):
        # A lint name with a digit is still a failure, not one whose items are skipped.
        self.assert_break(
            log(("struct_missing", [at("struct", "moq_tokio::tls::Connect")]), ("trait_v2_missing", ["Foo"]))
        )

    def test_a_warnings_items_are_charged_to_no_lint(self):
        self.assert_reexported(
            log(
                ("struct_missing", [at("struct", "moq_tokio::tls::Connect")]),
                ("warning struct_now_doc_hidden", [at("struct", "moq_tokio::Gone")]),
            )
        )

    def test_a_private_module_is_no_path(self):
        imp = self.doc.module("imp", self.doc.root, visibility="crate")
        self.doc.use(imp, "Foo", self.doc.foreign("struct"))
        self.assert_break(log(("struct_missing", [at("struct", "moq_tokio::imp::Foo")])))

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
        private = self.doc.add("private", {"module": {"items": []}}, visibility="crate")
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
                run = subprocess.run([sys.executable, SCRIPT, "sources", doc, text], capture_output=True, text=True)
                self.assertEqual(run.returncode, code, run.stderr)
                self.assertEqual(run.stdout, "moq_crypto\n" if code == 0 else "")
            self.assertIn("moq_tokio::tls::Listen is not re-exported", run.stderr)


class View(unittest.TestCase):
    """The view of moq_crypto that moq_tokio's re-exports of it make."""

    def setUp(self):
        self.source = Doc("moq_crypto")
        tls = self.source.module("tls", self.source.root)
        self.connect = self.source.local("Connect", "struct", tls, ["moq_crypto", "tls", "Connect"])
        # Defined in a private module, as its definition path shows.
        self.parse = self.source.local("parse", "function", tls, ["moq_crypto", "tls", "parse", "parse"])
        self.cli = self.source.module("cli", self.source.root)

        self.doc = Doc()
        tls = self.doc.module("tls", self.doc.root)
        self.doc.use(tls, "Connect", self.doc.foreign("struct", ["moq_crypto", "tls", "Connect"]))
        self.doc.use(tls, "parse_fingerprint", self.doc.foreign("function", ["moq_crypto", "tls", "parse", "parse"]))
        self.doc.use(self.doc.root, "cli", self.doc.foreign("module", ["moq_crypto", "cli"]))
        self.doc.use(self.doc.root, "Path", self.doc.foreign("struct", ["kixel_net", "Path"], crate="4"))

    def tree(self, view, id=None):
        """Each path the view's root makes importable, mapped to the source item it names."""
        id = view["root"] if id is None else id
        out = {}
        for child in view["index"][str(id)]["inner"]["module"]["items"]:
            item = view["index"][str(child)]
            if "module" in item["inner"]:
                out.update({f"{item['name']}::{k}": v for k, v in self.tree(view, child).items()})
            else:
                out[item["inner"]["use"]["name"]] = item["inner"]["use"]["id"]
        return out

    def test_reexports_each_moved_item_at_its_old_path_alone(self):
        view = reexports.view(self.doc.json(), self.source.json())
        self.assertEqual(view["index"][str(view["root"])]["name"], "moq_tokio")
        self.assertTrue(view["index"][str(view["root"])]["inner"]["module"]["is_crate"])
        self.assertEqual(
            self.tree(view),
            {"tls::Connect": self.connect, "tls::parse_fingerprint": self.parse, "cli": self.cli},
        )
        # The source's own items are untouched, so their fields and impls still resolve.
        for id, item in self.source.index.items():
            self.assertEqual(view["index"][id], item)

    def test_a_moved_item_the_source_does_not_document(self):
        self.doc.use(self.doc.root, "Gone", self.doc.foreign("struct", ["moq_crypto", "Gone"]))
        with self.assertRaises(LookupError):
            reexports.view(self.doc.json(), self.source.json())

    def assert_verified(self, text, ok):
        self.assertEqual(reexports.verify(self.doc.json(), self.source.json(), text) == [], ok)

    def test_verify(self):
        # Items still defined in moq_tokio are missing from every view; the first run settled them.
        self.assert_verified(log(("struct_missing", [at("struct", "moq_tokio::client::Client")])), True)
        # So is an item moved to another source, which its own view holds.
        self.assert_verified(log(("struct_missing", [at("struct", "moq_tokio::Path")])), True)
        self.assert_verified(log(("struct_missing", [at("struct", "moq_tokio::tls::Connect")])), False)
        self.assert_verified(log(("struct_missing", [at("struct", "moq_tokio::cli::Deprecated")])), False)
        self.assert_verified(
            log(("inherent_method_missing", ["Connect::load, previously in file src/tls.rs:9"])), False
        )
        self.assert_verified(log(("warning struct_now_doc_hidden", [at("struct", "moq_tokio::tls::Connect")])), True)


if __name__ == "__main__":
    unittest.main()
