"""Check the public paths reported by rustdoc-additions.py."""

import copy
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("rustdoc-additions.py")


class Additions(unittest.TestCase):
    def setUp(self):
        self.index = {}
        self.items = []
        root = self.add("demo", {"module": {"items": self.items}})
        self.doc = {"index": self.index, "root": root, "paths": {}}
        self.old = copy.deepcopy(self.doc)

    def add(self, name, inner, visibility="public", **attrs):
        key = len(self.index)
        self.index[str(key)] = dict(id=key, name=name, visibility=visibility, inner=inner, **attrs)
        return key

    def diff(self, *, new=False):
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for name, doc in [("current", self.doc), ("baseline", self.old)]:
                path = Path(directory, name)
                path.write_text(json.dumps(doc))
                paths.append(path)
                if new:
                    break
            lines = subprocess.check_output([sys.executable, SCRIPT, *paths], text=True).splitlines()
            if not lines:
                return []
            self.assertEqual(lines[:2], ["--- baseline", "+++ current"])
            return [line for line in lines[2:] if not line.startswith("@@")]

    def test_fields_variants_and_methods(self):
        fields = [self.add("count", {"struct_field": {}}), self.add("secret", {"struct_field": {}}, "crate")]
        method = self.add("get", {"function": {}})
        private = self.add("internal", {"function": {}}, "default")
        clone = self.add("clone", {"function": {}}, "default")
        impl = {
            "is_synthetic": False,
            "blanket_impl": None,
            "trait": None,
            "items": [method, private],
            "for": {"resolved_path": {"path": "demo::Data", "id": 99, "args": None}},
        }
        impls = [
            self.add(None, {"impl": impl}),
            self.add(None, {"impl": dict(impl, trait={"path": "Clone", "id": 90, "args": None}, items=[clone])}),
            self.add(None, {"impl": dict(impl, trait={"path": "Send"}, is_synthetic=True)}),
            self.add(None, {"impl": dict(impl, trait={"path": "Into"}, blanket_impl={"generic": "T"})}),
        ]
        self.items.append(self.add("Data", {"struct": {"kind": {"plain": {"fields": fields}}, "impls": impls}}))
        variants = []
        self.items.append(self.add("Event", {"enum": {"variants": variants, "impls": []}}))
        self.items.append(
            self.add(
                "Read", {"trait": {"items": [self.add("read", {"function": {}}, "default")], "implementations": []}}
            )
        )
        self.assertEqual(
            self.diff(),
            [
                "+enum demo::Event",
                "+impl <demo::Data as Clone>",
                "+method <demo::Data as Clone>::clone",
                "+method demo::Data::get",
                "+method demo::Read::read",
                "+struct demo::Data",
                "+struct_field demo::Data::count",
                "+trait demo::Read",
            ],
        )
        self.old = copy.deepcopy(self.doc)
        variants.append(self.add("Changed", {"variant": {"kind": "plain"}}, "default"))
        fields.append(self.add("size", {"struct_field": {}}))
        self.assertEqual(
            self.diff(),
            [
                "+struct_field demo::Data::size",
                "+variant demo::Event::Changed",
            ],
        )

    def test_new_crate_reexports_private_module_and_aliases(self):
        items = []
        module = self.add("private", {"module": {"items": items}}, "crate")
        function = self.add("run", {"function": {}})
        items.extend([function, self.add("LIMIT", {"constant": {}}), self.add("Id", {"type_alias": {}})])
        for name, target, glob in [("private", module, True), ("start", function, False), ("External", 99, False)]:
            self.items.append(self.add(None, {"use": {"name": name, "id": target, "is_glob": glob}}))
        items.append(self.add(None, {"use": {"name": "cycle", "id": module, "is_glob": True}}))
        self.assertEqual(
            self.diff(new=True),
            [
                "+constant demo::LIMIT",
                "+function demo::run",
                "+function demo::start",
                "+module demo",
                "+type_alias demo::Id",
                "+use demo::External",
            ],
        )

    def test_distinct_conversions_and_import_spelling(self):
        impls = []
        key = self.add("Data", {"struct": {"kind": "unit", "impls": impls}})
        self.items.append(key)
        self.doc["paths"]["42"] = {"path": ["core", "convert", "From"]}

        def conversion(source, target):
            def args(name):
                return {"angle_bracketed": {"args": [{"type": {"primitive": name}}], "constraints": []}}

            impl = {
                "is_synthetic": False,
                "blanket_impl": None,
                "items": [],
                "trait": {"path": "From", "id": 42, "args": args(source)},
                "for": {"resolved_path": {"path": "Data", "id": key, "args": args(target)}},
            }
            impls.append(self.add(None, {"impl": impl}))
            return impl

        rate = self.add("Rate", {"struct": {"kind": "unit", "impls": []}})
        self.items.append(rate)
        existing = conversion("u8", "u16")
        moved = conversion("Rate", "u16")
        moved["trait"]["args"]["angle_bracketed"]["args"][0]["type"] = {
            "resolved_path": {"id": rate, "path": "Rate", "args": None}
        }
        self.old = copy.deepcopy(self.doc)
        self.items.remove(rate)
        self.doc["paths"][str(rate)] = {"path": ["external", "Rate"], "kind": "struct"}
        self.items.append(self.add(None, {"use": {"name": "Rate", "id": rate, "is_glob": False}}))
        existing["trait"]["path"] = "convert::From"
        conversion("u8", "u32")
        conversion("u16", "u16")
        del self.index[str(rate)]
        self.assertEqual(
            self.diff(),
            [
                "+impl <demo::Data<u16> as core::convert::From<u16>>",
                "+impl <demo::Data<u32> as core::convert::From<u8>>",
            ],
        )

    def test_moved_item_retains_its_path_and_kind(self):
        self.items.append(self.add("run", {"function": {}}))
        self.old = copy.deepcopy(self.doc)
        self.doc["paths"]["99"] = {"kind": "function", "crate_id": 1, "path": ["other", "run"]}
        self.items[:] = [self.add(None, {"use": {"name": "run", "id": 99, "is_glob": False}})]
        self.assertEqual(self.diff(), [])

    def test_documentation_and_non_public_items(self):
        visible = self.add("run", {"function": {}})
        self.items.append(visible)
        self.old = copy.deepcopy(self.doc)
        self.index[str(visible)].update(docs="Changed", span={"begin": [3, 1]})
        self.items.append(self.add("private", {"function": {}}, "crate"))
        self.items.append(self.add("internal", {"function": {}}, attrs=["#[doc(hidden)]"]))
        hidden = self.add("hidden", {"function": {}}, attrs=[{"other": "#[doc(hidden)]"}])
        self.items.append(self.add(None, {"use": {"name": "alias", "id": hidden, "is_glob": False}}))
        self.assertEqual(self.diff(), [])


if __name__ == "__main__":
    unittest.main()
