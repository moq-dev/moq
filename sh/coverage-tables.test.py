#!/usr/bin/env python3
"""Check sh/coverage-tables.py against a scratch tree."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "coverage-tables.py"
SOURCE = """\
pub enum Restart {
    Redial,
    Wait,
}
pub struct Reader {
    pub(crate) bound: u64,
}
impl<F: Fn() -> u64> Reader<F> {
    pub fn sync(&mut self) {}
}
pub struct Mirror<T>(T);
impl<T: AsRef<Reader>> Mirror<T> where T: Into<Reader> {
    fn sync(&self) {}
}
impl<T> std::fmt::Debug for Mirror<Vec<Reader>> {}
"""
SKILL = """\
---
name: verify-x
paths:
  - "src/**"
---
# Verify

## Coverage

| Code | Model |
| --- | --- |
| `src/lib.rs` `Reader::sync` (`Unmodelled::thing`), `bound` | `Sync` |
| `src/lib.rs` `Restart::Wait`; `src/other.rs` `run` | `Wait` |

## Left out
"""


class CoverageTablesTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.write("src/lib.rs", SOURCE)
        self.write("src/other.rs", "async fn run() {}\n")
        self.write(".claude/skills/verify-x/SKILL.md", SKILL)

    def write(self, path, text):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text)

    def check(self):
        return subprocess.run([sys.executable, SCRIPT, "--root", self.root], capture_output=True, text=True)

    def test_external_tree_without_skills(self):
        (self.root / ".claude/skills/verify-x/SKILL.md").unlink()
        self.assertEqual(self.check().returncode, 0)

    def test_typescript_declarations_and_direct_members(self):
        self.write(
            "lib.ts",
            """
            export type State = number;
            export function run() {}
            export class Reader { bound = 1; sync() { const nested = { lost: 2 }; } }
            export const policy = { bound: 2, sync() {} } as const;
            class Other { sync() {} }
        """,
        )
        table = (
            SKILL.replace(
                "`src/lib.rs` `Reader::sync`",
                "`lib.ts` `State` `run` `Reader.bound` `Reader.sync` `policy` `policy.bound` `policy.sync`",
            )
            .replace(", `bound`", "")
            .replace('"src/**"', '"**"')
        )
        self.write(".claude/skills/verify-x/SKILL.md", table)
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        source = (self.root / "lib.ts").read_text().replace("sync()", "resync()", 1)
        self.write("lib.ts", source.replace("bound: 2", "nested: { bound: 2 }"))
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("`Reader.sync` is not defined", result.stderr)
        self.assertIn("`policy.bound` is not defined", result.stderr)

    def test_items_fields_and_variants_pass(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_renamed_function_fails(self):
        self.write("src/lib.rs", SOURCE.replace("fn sync", "fn resync"))
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("SKILL.md:12: `Reader::sync`: no `sync` defined", result.stderr)

    def test_a_rename_is_not_hidden_by_another_types_member(self):
        self.write("src/lib.rs", SOURCE.replace("pub fn sync", "pub fn resync"))
        self.assertIn("`Reader::sync`: no `sync` defined in its `Reader`", self.check().stderr)

    def test_a_renamed_type_fails(self):
        self.write("src/lib.rs", SOURCE.replace("enum Restart", "enum Policy"))
        self.assertIn("no `Restart` defined", self.check().stderr)

    def test_a_moved_file_fails(self):
        (self.root / "src/other.rs").unlink()
        self.assertIn("`src/other.rs` is not a Rust or TypeScript file", self.check().stderr)

    def test_a_cell_without_a_path_fails(self):
        self.write(".claude/skills/verify-x/SKILL.md", SKILL.replace("`src/lib.rs` `Reader", "`Reader"))
        self.assertIn("must start with a repo-relative path", self.check().stderr)

    def test_a_call_is_not_a_definition(self):
        caller = "pub fn other(&mut self) {\n        sync();\n    }"
        self.write("src/lib.rs", SOURCE.replace("pub fn sync(&mut self) {}", caller))
        self.assertIn("`Reader::sync`: no `sync` defined", self.check().stderr)

    def test_a_path_outside_the_scope_fails(self):
        self.write(".claude/skills/verify-x/SKILL.md", SKILL.replace('"src/**"', '"src/*.ts"'))
        result = self.check()
        self.assertIn("SKILL.md:12: `src/lib.rs` is outside the skill's `paths:` scope", result.stderr)
        self.assertIn("`src/other.rs` is outside", result.stderr)

    def test_a_skill_without_a_scope_fails(self):
        self.write(".claude/skills/verify-x/SKILL.md", SKILL.replace('paths:\n  - "src/**"\n', ""))
        self.assertIn("no `paths:` frontmatter", self.check().stderr)

    def test_an_empty_file_fails(self):
        self.write("src/other.rs", "")
        self.assertIn("`run`: no `run` defined", self.check().stderr)


if __name__ == "__main__":
    unittest.main()
