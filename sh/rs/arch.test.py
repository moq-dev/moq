"""Unit tests for sh/rs/arch.py architectural boundary lints."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def write_crate(root: Path, rel: str, manifest: str, lib_rs: str = "") -> None:
    crate = root / rel
    (crate / "src").mkdir(parents=True, exist_ok=True)
    (crate / "Cargo.toml").write_text(manifest)
    (crate / "src/lib.rs").write_text(lib_rs)


class ArchLintTest(unittest.TestCase):
    def _make_workspace(self, directory: str, members: list[str]) -> Path:
        root = Path(directory)
        (root / "sh/rs").mkdir(parents=True)
        shutil.copyfile(ROOT / "sh/rs/arch.py", root / "sh/rs/arch.py")
        quoted = ", ".join(f'"{m}"' for m in members)
        (root / "Cargo.toml").write_text(f'[workspace]\nmembers = [{quoted}]\nresolver = "2"\n')
        return root

    def _run(self, root: Path) -> subprocess.CompletedProcess[str]:
        # Generate Cargo.lock so `--locked` succeeds in the synthetic workspace.
        subprocess.run(["cargo", "generate-lockfile"], cwd=root, check=True, capture_output=True)
        return subprocess.run(["python3", "sh/rs/arch.py"], cwd=root, capture_output=True, text=True)

    def test_repo_passes(self):
        result = subprocess.run(["python3", "sh/rs/arch.py"], cwd=ROOT, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_rejects_cli_binary_suffix(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            root = self._make_workspace(directory, ["rs/demo"])
            write_crate(
                root,
                "rs/demo",
                '[package]\nname = "demo"\nversion = "0.0.0"\nedition = "2024"\n'
                '[[bin]]\nname = "demo-cli"\npath = "src/main.rs"\n',
            )
            (root / "rs/demo/src/main.rs").write_text("fn main() {}\n")
            result = self._run(root)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("demo-cli", result.stderr)

    def test_rejects_kio_moq_dep_and_relay_media_dep(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            root = self._make_workspace(directory, ["rs/kio", "rs/hang", "rs/moq-relay"])
            write_crate(root, "rs/hang", '[package]\nname = "hang"\nversion = "0.0.0"\nedition = "2024"\n')
            write_crate(
                root,
                "rs/kio",
                '[package]\nname = "kio"\nversion = "0.0.0"\nedition = "2024"\n'
                '[dependencies]\nhang = { path = "../hang" }\n',
            )
            write_crate(
                root,
                "rs/moq-relay",
                '[package]\nname = "moq-relay"\nversion = "0.0.0"\nedition = "2024"\n'
                '[dependencies]\nhang = { path = "../hang" }\n',
            )
            result = self._run(root)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("kio: must remain MoQ-agnostic", result.stderr)
            self.assertIn("moq-relay: must remain media-agnostic", result.stderr)

    def test_rejects_moq_net_tokio_call_and_verus_drift(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            root = self._make_workspace(directory, ["rs/kio", "rs/moq-net"])
            write_crate(
                root,
                "rs/kio",
                '[package]\nname = "kio"\nversion = "0.0.0"\nedition = "2024"\n'
                '[dependencies]\nfoo = { path = "../moq-net" }\n',
            )
            write_crate(
                root,
                "rs/moq-net",
                '[package]\nname = "foo"\nversion = "0.0.0"\nedition = "2024"\n',
                lib_rs="pub fn bad() { let _ = tokio::spawn(async {}); }\n",
            )
            (root / "rs/kio/verify").mkdir(parents=True)
            (root / "rs/kio/verify/Cargo.toml").write_text(
                '[package]\nname = "kio-verify"\nversion = "0.0.0"\n[dependencies]\nvstd = "0.0.0"\n'
            )
            result = self._run(root)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("must not call `tokio::`", result.stderr)
            self.assertIn("missing non-optional dependencies", result.stderr)

    def test_rejects_auth_scope_wire_drift_between_rust_and_js(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            root = self._make_workspace(directory, ["rs/moq-auth"])
            write_crate(root, "rs/moq-auth", '[package]\nname = "moq-auth"\nversion = "0.0.0"\nedition = "2024"\n')
            (root / "rs/moq-auth/src/wire.rs").write_text(
                "pub(crate) struct Scope {\n\troot: String,\n\tpublish: Option<()>,\n\tmax_lifetime: Option<u64>,\n}\n"
            )
            (root / "js/auth/src").mkdir(parents=True)
            (root / "js/auth/src/claims.ts").write_text(
                "export const ScopeSchema = z.strictObject({\n"
                "\troot: z.string(),\n"
                "\tpublish: z.optional(z.string()),\n"
                "});\n"
            )
            result = self._run(root)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Scope wire drift", result.stderr)
            self.assertIn("max_lifetime", result.stderr)


if __name__ == "__main__":
    unittest.main()
