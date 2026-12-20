"""Unit tests for sh/rs/arch.py: each test breaks one rule in a minimal passing workspace."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def package(name: str, deps: str = "") -> str:
    return f'[package]\nname = "{name}"\nversion = "0.0.0"\nedition = "2024"\n{deps}'


# The smallest workspace arch.py accepts: kio and moq-net with their Verus manifests, and a
# relay on allowlisted crates. Tests replace or add files by path.
BASE = {
    "Cargo.toml": (
        '[workspace]\nmembers = ["rs/*", "rs/kio/macros"]\n'
        'exclude = ["rs/kio/verify", "rs/moq-net/verify-verus"]\nresolver = "2"\n'
    ),
    "rs/kio/Cargo.toml": package("kio", '[dependencies]\nkio-macros = { path = "macros" }\n'),
    "rs/kio/macros/Cargo.toml": package("kio-macros"),
    "rs/kio/verify/Cargo.toml": package(
        "kio-verify", '[dependencies]\nkio-macros = { path = "../macros" }\nvstd = "0.0.0"\n'
    ),
    "rs/moq-net/Cargo.toml": package("moq-net", '[dependencies]\nkio = { path = "../kio" }\n'),
    "rs/moq-net/verify-verus/Cargo.toml": package(
        "moq-net-verify", '[dependencies]\nkio = { path = "../../kio" }\nvstd = "0.0.0"\n'
    ),
    "rs/moq-relay/Cargo.toml": package(
        "moq-relay", '[dependencies]\nkio = { path = "../kio" }\nmoq-net = { path = "../moq-net" }\n'
    ),
}


class ArchLintTest(unittest.TestCase):
    def run_arch(self, changes: dict[str, str] | None = None) -> list[str]:
        """Run arch.py on BASE with `changes` (path to contents), returning its error lines."""
        files = BASE | (changes or {})
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "sh/rs").mkdir(parents=True)
            shutil.copyfile(ROOT / "sh/rs/arch.py", root / "sh/rs/arch.py")
            for rel, text in files.items():
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
                if path.name == "Cargo.toml" and rel != "Cargo.toml":
                    (path.parent / "src").mkdir(exist_ok=True)
                    lib = path.parent / "src/lib.rs"
                    if not lib.exists():
                        lib.write_text("")
            # Path dependencies only, so the lockfile resolves offline and `--locked` succeeds.
            subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, check=True, capture_output=True)
            result = subprocess.run(["python3", "sh/rs/arch.py"], cwd=root, capture_output=True, text=True)
            # cargo's own warnings pass through on stderr too.
            lines = [line for line in result.stderr.splitlines() if line.startswith("error: ")]
            self.assertEqual(result.returncode != 0, bool(lines), result.stderr)
            return lines

    def test_repo_passes(self):
        result = subprocess.run(["python3", "sh/rs/arch.py"], cwd=ROOT, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_base_passes(self):
        self.assertEqual(self.run_arch(), [])

    def test_rejects_cli_binary_suffix(self):
        relay = BASE["rs/moq-relay/Cargo.toml"] + '[[bin]]\nname = "moq-relay-cli"\npath = "src/main.rs"\n'
        errors = self.run_arch({"rs/moq-relay/Cargo.toml": relay, "rs/moq-relay/src/main.rs": "fn main() {}\n"})
        self.assertEqual(errors, ["error: moq-relay: binary target `moq-relay-cli` must not end with `-cli`"])

    def test_rejects_quic_dependency_outside_allowlist(self):
        errors = self.run_arch(
            {
                "rs/noq/Cargo.toml": package("noq"),
                "rs/moq-tokio/Cargo.toml": package("moq-tokio", '[dependencies]\nnoq = { path = "../noq" }\n'),
            }
        )
        self.assertEqual(errors, ["error: moq-tokio: forbidden dependency on `noq` (kind=normal); use kuic"])

    def test_quic_allowlist_matches_dependency_kind(self):
        trait = {"rs/web-transport-trait/Cargo.toml": package("web-transport-trait")}
        dev = '[dev-dependencies]\nweb-transport-trait = { path = "../web-transport-trait" }\n'
        self.assertEqual(self.run_arch(trait | {"rs/qmux/Cargo.toml": package("qmux", dev)}), [])

        normal = dev.replace("dev-dependencies", "dependencies")
        errors = self.run_arch(trait | {"rs/qmux/Cargo.toml": package("qmux", normal)})
        self.assertEqual(errors, ["error: qmux: forbidden dependency on `web-transport-trait` (kind=normal); use kuic"])

    def test_rejects_kio_moq_dependency(self):
        kio = BASE["rs/kio/Cargo.toml"] + '[dev-dependencies]\nhang = { path = "../hang" }\n'
        errors = self.run_arch({"rs/hang/Cargo.toml": package("hang"), "rs/kio/Cargo.toml": kio})
        self.assertEqual(errors, ["error: kio: must remain MoQ-agnostic; cannot depend on `hang`"])

    def test_rejects_kixel_net_moq_dependency(self):
        kixel = package("kixel-net", '[dependencies]\nmoq-net = { path = "../moq-net" }\n')
        errors = self.run_arch({"rs/kixel-net/Cargo.toml": kixel})
        self.assertEqual(errors, ["error: kixel-net: must remain MoQ-agnostic; cannot depend on `moq-net`"])

    def test_rejects_kixel_net_tokio_dependency(self):
        kixel = package("kixel-net", '[dependencies]\ntokio = { path = "../tokio" }\n')
        errors = self.run_arch({"rs/tokio/Cargo.toml": package("tokio"), "rs/kixel-net/Cargo.toml": kixel})
        self.assertEqual(errors, ["error: kixel-net: library must not depend on `tokio`; use kio"])

    def test_rejects_kixel_net_tokio_call(self):
        source = "// tokio::spawn in a comment is fine\npub fn bad() { tokio::spawn(); }\n"
        errors = self.run_arch({"rs/kixel-net/Cargo.toml": package("kixel-net"), "rs/kixel-net/src/lib.rs": source})
        self.assertEqual(
            errors, ["error: rs/kixel-net/src/lib.rs:2: kixel-net library/unit tests must not call `tokio::`; use kio"]
        )

    def test_relay_allowlist(self):
        hang = {"rs/hang/Cargo.toml": package("hang")}
        relay = BASE["rs/moq-relay/Cargo.toml"] + 'hang = { path = "../hang" }\n'
        errors = self.run_arch(hang | {"rs/moq-relay/Cargo.toml": relay})
        self.assertEqual(
            errors,
            [
                "error: moq-relay: `hang` is not in RELAY_DEP_ALLOWLIST; media logic belongs in a gateway "
                "or moq-mux, and a crate with none may join the allowlist"
            ],
        )

        # Test harnesses may use any crate.
        relay = BASE["rs/moq-relay/Cargo.toml"] + '[dev-dependencies]\nhang = { path = "../hang" }\n'
        self.assertEqual(self.run_arch(hang | {"rs/moq-relay/Cargo.toml": relay}), [])

    def test_rejects_moq_net_tokio_dependency(self):
        dep = 'tokio = { path = "../tokio" }\n'
        verus = BASE["rs/moq-net/verify-verus/Cargo.toml"].replace("vstd", 'tokio = { path = "../../tokio" }\nvstd')
        errors = self.run_arch(
            {
                "rs/tokio/Cargo.toml": package("tokio"),
                "rs/moq-net/Cargo.toml": BASE["rs/moq-net/Cargo.toml"] + dep,
                "rs/moq-net/verify-verus/Cargo.toml": verus,
            }
        )
        self.assertEqual(errors, ["error: moq-net: library must not depend on `tokio`; use kio"])

    def test_rejects_moq_net_tokio_call(self):
        source = "// tokio::spawn in a comment is fine\npub fn bad() { tokio::spawn(); }\n"
        errors = self.run_arch({"rs/moq-net/src/lib.rs": source})
        self.assertEqual(
            errors, ["error: rs/moq-net/src/lib.rs:2: moq-net library/unit tests must not call `tokio::`; use kio"]
        )

    def test_rejects_verus_missing_and_extra_dependencies(self):
        verify = package("kio-verify", '[dependencies]\nkio = { path = "../" }\nvstd = "0.0.0"\n')
        errors = self.run_arch({"rs/kio/verify/Cargo.toml": verify})
        self.assertEqual(
            errors,
            [
                "error: rs/kio/verify/Cargo.toml: missing dependencies from rs/kio/Cargo.toml: kio-macros",
                "error: rs/kio/verify/Cargo.toml: extra dependencies not in rs/kio/Cargo.toml: kio",
            ],
        )

    def test_rejects_verus_optional_dependency(self):
        verify = BASE["rs/kio/verify/Cargo.toml"].replace('path = "../macros"', 'path = "../macros", optional = true')
        errors = self.run_arch({"rs/kio/verify/Cargo.toml": verify})
        self.assertEqual(
            errors, ["error: rs/kio/verify/Cargo.toml: optional dependencies rs/kio/Cargo.toml requires: kio-macros"]
        )

    def test_verus_proves_the_default_feature_graph(self):
        main = "rs/kio/Cargo.toml"
        verify = "rs/kio/verify/Cargo.toml"
        features = '\n[features]\ndefault = ["unsafe"]\nunsafe = ["dep:kio-macros"]\n'
        pair = {
            path: BASE[path].replace('macros" }', 'macros", optional = true }') + features for path in (main, verify)
        }
        self.assertEqual(self.run_arch(pair), [])
        pair[verify] = pair[verify].replace('default = ["unsafe"]', "default = []")
        self.assertIn(f"error: {verify}: default features differ from {main}", self.run_arch(pair))

    def test_rejects_verus_feature_drift(self):
        verify = BASE["rs/kio/verify/Cargo.toml"].replace(
            'path = "../macros"', 'path = "../macros", default-features = false'
        )
        errors = self.run_arch({"rs/kio/verify/Cargo.toml": verify})
        self.assertEqual(
            errors,
            [
                "error: rs/kio/verify/Cargo.toml: `kio-macros` builds with "
                "{'version': None, 'features': [], 'default-features': False}, "
                "but rs/kio/Cargo.toml with {'version': None, 'features': [], 'default-features': True}"
            ],
        )

    def test_workspace_inheritance(self):
        inherit = {
            "Cargo.toml": BASE["Cargo.toml"]
            + '[workspace.dependencies]\nkio = { path = "rs/kio" }\nkio-macros = { path = "rs/kio/macros" }\n',
            "rs/kio/Cargo.toml": package("kio", "[dependencies]\nkio-macros = { workspace = true }\n"),
            "rs/moq-net/Cargo.toml": package("moq-net", "[dependencies]\nkio = { workspace = true }\n"),
            "rs/moq-relay/Cargo.toml": BASE["rs/moq-relay/Cargo.toml"].replace(
                'kio = { path = "../kio" }', "kio = { workspace = true }"
            ),
        }
        relay = inherit["rs/moq-relay/Cargo.toml"]
        self.assertEqual(self.run_arch(inherit), [])

        # A member that pins the dependency itself fails.
        errors = self.run_arch(inherit | {"rs/moq-relay/Cargo.toml": BASE["rs/moq-relay/Cargo.toml"]})
        self.assertEqual(
            errors, ["error: rs/moq-relay/Cargo.toml: [dependencies] `kio` must use `{ workspace = true }`"]
        )

        # Path-only dev-dependencies are exempt; an unpublished crate's versioned one still inherits.
        dev = relay + '[dev-dependencies]\nkio-macros = { path = "../kio/macros" }\n'
        self.assertEqual(self.run_arch(inherit | {"rs/moq-relay/Cargo.toml": dev}), [])
        unpub = package(
            "moq-unpub",
            'publish = false\n[dev-dependencies]\nkio-macros = { version = "0.0.0", path = "../kio/macros" }\n',
        )
        errors = self.run_arch(inherit | {"rs/moq-unpub/Cargo.toml": unpub})
        self.assertEqual(
            errors, ["error: rs/moq-unpub/Cargo.toml: [dev-dependencies] `kio-macros` must use `{ workspace = true }`"]
        )

        # Target-specific tables are checked too.
        hang = package("hang", "[target.'cfg(unix)'.dependencies]\nkio-macros = { path = \"../kio/macros\" }\n")
        errors = self.run_arch(inherit | {"rs/hang/Cargo.toml": hang})
        self.assertEqual(
            errors,
            [
                "error: rs/hang/Cargo.toml: [target.'cfg(unix)'.dependencies] `kio-macros` "
                "must use `{ workspace = true }`"
            ],
        )

        # Turning off default features the root entry keeps is exempt, since inheritance cannot express it.
        hang = package("hang", '[dependencies]\nkio-macros = { path = "../kio/macros", default-features = false }\n')
        self.assertEqual(self.run_arch(inherit | {"rs/hang/Cargo.toml": hang}), [])

    def test_rejects_versioned_workspace_dev_dependency(self):
        base = {
            "Cargo.toml": (
                BASE["Cargo.toml"]
                + '[workspace.dependencies]\nkio-macros = { version = "0.0.0", path = "rs/kio/macros" }\n'
            ),
            "rs/kio/Cargo.toml": package("kio", "[dependencies]\nkio-macros = { workspace = true }\n"),
        }
        # Inheriting a versioned workspace dependency in [dev-dependencies] breaks release-plz ordering.
        relay = BASE["rs/moq-relay/Cargo.toml"] + "[dev-dependencies]\nkio-macros = { workspace = true }\n"
        errors = self.run_arch(base | {"rs/moq-relay/Cargo.toml": relay})
        self.assertEqual(
            errors,
            [
                "error: rs/moq-relay/Cargo.toml: [dev-dependencies] `kio-macros` must be path-only "
                "(drop `workspace = true` so `cargo publish` strips it)"
            ],
        )

        # Inline version + path (including wildcard `*`) on a publishable crate is rejected.
        for ver in ("0.0.0", "*"):
            inline = BASE["rs/moq-relay/Cargo.toml"] + (
                f'[dev-dependencies]\nkio-macros = {{ version = "{ver}", path = "../kio/macros" }}\n'
            )
            errors = self.run_arch(base | {"rs/moq-relay/Cargo.toml": inline})
            self.assertEqual(
                errors,
                [
                    "error: rs/moq-relay/Cargo.toml: [dev-dependencies] `kio-macros` must be path-only "
                    "(drop `version` so `cargo publish` strips it)"
                ],
            )

        # Target-specific dev-dependencies are checked too.
        target_dev = BASE["rs/moq-relay/Cargo.toml"] + (
            "[target.'cfg(unix)'.dev-dependencies]\nkio-macros = { workspace = true }\n"
        )
        errors = self.run_arch(base | {"rs/moq-relay/Cargo.toml": target_dev})
        self.assertEqual(
            errors,
            [
                "error: rs/moq-relay/Cargo.toml: [target.'cfg(unix)'.dev-dependencies] `kio-macros` "
                "must be path-only (drop `workspace = true` so `cargo publish` strips it)"
            ],
        )

        # A registry-only dev-dependency on a workspace member is rejected too (cannot run offline
        # through `cargo generate-lockfile`, so call `workspace_inheritance` directly).
        import importlib.util

        spec = importlib.util.spec_from_file_location("arch", ROOT / "sh/rs/arch.py")
        assert spec and spec.loader
        arch = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(arch)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Cargo.toml").write_text(base["Cargo.toml"])
            manifest = root / "rs/moq-relay/Cargo.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(BASE["rs/moq-relay/Cargo.toml"] + '[dev-dependencies]\nkio-macros = "0.0.0"\n')
            errors = arch.workspace_inheritance(root, [(manifest, True)])
            self.assertEqual(
                errors,
                [
                    "rs/moq-relay/Cargo.toml: [dev-dependencies] `kio-macros` must be path-only "
                    '(use `path = "..."` without `version` so `cargo publish` strips it)'
                ],
            )

        # Unpublished crates are exempt because they are never published to crates.io.
        unpub = package("moq-unpub", "publish = false\n[dev-dependencies]\nkio-macros = { workspace = true }\n")
        self.assertEqual(self.run_arch(base | {"rs/moq-unpub/Cargo.toml": unpub}), [])


if __name__ == "__main__":
    unittest.main()
