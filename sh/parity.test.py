"""Unit tests for sh/parity.py: each test changes one side of a matching Scope pair."""

import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

RUST = """const QUOTE: char = '"';
/* outer /* nested } */ } */
#[derive(Serialize)]
pub(crate) struct Scope {
\t#[serde(skip_serializing_if = "String::is_empty")]
\troot: String,
\t// A comment holding } and a field: name.
\t#[doc = r#"a"}"#]
\tpublish: Option<HashMap<String, u64>>,
}
"""

JS = """export const ScopeSchema = z.pipe(
\tz.strictObject({
\t\t/** The root, `}` and all. */
\t\troot: z._default(z.string(), "}"),
\t\tpublish: z.optional(z.object({ nested: z.string() })),
\t}),
\tz.transform((scope) => scope),
);
"""


class ParityTest(unittest.TestCase):
    def run_parity(self, rust: str = RUST, js: str = JS) -> list[str]:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for rel, text in (("rs/moq-auth/src/wire.rs", rust), ("js/auth/src/claims.ts", js)):
                (root / rel).parent.mkdir(parents=True)
                (root / rel).write_text(text)
            result = subprocess.run(["python3", str(ROOT / "sh/parity.py"), str(root)], capture_output=True, text=True)
            lines = result.stderr.splitlines()
            self.assertEqual(result.returncode != 0, bool(lines), result.stderr)
            return lines

    def test_repo_passes(self):
        result = subprocess.run(["python3", "sh/parity.py"], cwd=ROOT, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_matching_pair_passes(self):
        self.assertEqual(self.run_parity(), [])

    def test_rejects_rust_only_field_after_comment_brace(self):
        rust = RUST.replace("}\n", "\tmax_lifetime: Option<u64>,\n}\n")
        self.assertEqual(
            self.run_parity(rust=rust),
            ["error: js/auth/src/claims.ts: ScopeSchema lacks Rust wire::Scope fields: max_lifetime"],
        )

    def test_rejects_js_only_field(self):
        js = JS.replace("\t}),\n\tz.transform", "\t\tsubscribe: z.optional(z.string()),\n\t}),\n\tz.transform")
        self.assertEqual(
            self.run_parity(js=js),
            ["error: rs/moq-auth/src/wire.rs: wire::Scope lacks JS ScopeSchema fields: subscribe"],
        )

    def test_rejects_unreadable_entry(self):
        js = JS.replace("\t\troot:", '\t\t"root":')
        self.assertEqual(
            self.run_parity(js=js),
            ['error: js/auth/src/claims.ts: line 4: unrecognized Scope entry `"root": z._default(z.string(), "}"),`'],
        )

    def test_rejects_rust_field_after_nested_comment(self):
        rust = RUST.replace("\tpublish:", "\t/* outer /* nested */ } */\n\tmax_lifetime: u64,\n\tpublish:")
        self.assertEqual(
            self.run_parity(rust=rust),
            ["error: js/auth/src/claims.ts: ScopeSchema lacks Rust wire::Scope fields: max_lifetime"],
        )

    def test_rejects_serde_rename(self):
        rust = RUST.replace('#[doc = r#"a"}"#]', '#[serde(rename = r#"a"}"#)]')
        self.assertEqual(
            self.run_parity(rust=rust),
            ["error: rs/moq-auth/src/wire.rs: `publish` has a serde rename or flatten, which this check cannot follow"],
        )

    def test_rejects_unbalanced_rust_brackets(self):
        rust = RUST.replace("}\n", "\tlimits: [u8; 1 << 2],\n}\n")
        self.assertEqual(
            self.run_parity(rust=rust),
            ["error: rs/moq-auth/src/wire.rs: line 4: unbalanced brackets in Scope"],
        )

    def test_rejects_js_regex(self):
        js = JS.replace("z.string(), ", "z.string().regex(/}/), ")
        self.assertEqual(
            self.run_parity(js=js),
            [
                "error: js/auth/src/claims.ts: line 4: `/` in ScopeSchema (a regular expression or division) "
                "is unsupported"
            ],
        )

    def test_rejects_missing_struct(self):
        self.assertEqual(
            self.run_parity(rust="pub struct Other {}\n"),
            ["error: rs/moq-auth/src/wire.rs: could not locate `struct Scope`"],
        )


if __name__ == "__main__":
    unittest.main()
