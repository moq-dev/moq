#!/usr/bin/env python3
"""Enforce Rust crate boundaries, naming, and Verus manifest sync.

Run from `just rs lint`.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

import tomllib

ROOT = Path(__file__).resolve().parents[2]

# Existing narrow exceptions for QUIC/WebTransport traits and wire framing; no
# new crate may add or deepen dependencies on quinn, noq, or web-transport.
QUIC_DEP_ALLOWLIST = {
    ("moq-tokio", "web-transport-proto", None),
    ("moq-uring", "web-transport-proto", None),
    ("qmux", "web-transport-trait", "dev"),
}

FORBIDDEN_QUIC_PREFIXES = ("quinn", "noq", "web-transport")

# moq-relay is media-agnostic: payload and media logic belong in gateways or moq-mux, so
# it builds on these workspace crates only (dev-dependencies such as test harnesses aside).
RELAY_DEP_ALLOWLIST = {
    "kio",
    "kixel-net",
    "kuic",
    "kuic-sock",
    "moq-auth",
    "moq-net",
    "moq-stats",
    "moq-tokio",
    "moq-uring",
    "qmux",
}

# Verus proof workspaces mirror their parent crate's non-optional dependencies.
VERUS_PAIRS = (
    ("rs/kio/Cargo.toml", "rs/kio/verify/Cargo.toml"),
    ("rs/moq-net/Cargo.toml", "rs/moq-net/verify-verus/Cargo.toml"),
)

TOKIO_CALL = re.compile(r"\btokio::")


def _dep_tables(manifest: dict) -> dict[str, dict]:
    """Each dependency table keyed by its target (`""` for plain `[dependencies]`)."""
    tables = {"": manifest.get("dependencies", {})}
    for target, spec in manifest.get("target", {}).items():
        if "dependencies" in spec:
            tables[target] = spec["dependencies"]
    return tables


def _optional(spec) -> bool:
    return isinstance(spec, dict) and bool(spec.get("optional"))


def _effective(name: str, spec, workspace_deps: dict) -> dict:
    """The version, features, and default-features a dependency spec builds with."""
    spec = {"version": spec} if isinstance(spec, str) else dict(spec)
    if spec.pop("workspace", False):
        base = workspace_deps.get(name)
        base = {"version": base} if isinstance(base, str) else dict(base or {})
        features = base.get("features", []) + spec.get("features", [])
        base.update({k: v for k, v in spec.items() if k != "features"})
        base["features"] = features
        spec = base
    return {
        # A path dependency builds the checked-out crate, so its version requirement never differs.
        "version": None if "path" in spec else spec.get("version"),
        "features": sorted(set(spec.get("features", []))),
        "default-features": spec.get("default-features", True),
    }


def verus_sync(root: Path) -> list[str]:
    """Verus proof manifests build with their parent crate's non-optional dependencies."""
    errors: list[str] = []
    workspace_deps = tomllib.loads((root / "Cargo.toml").read_text()).get("workspace", {}).get("dependencies", {})
    for main_rel, verus_rel in VERUS_PAIRS:
        main_path = root / main_rel
        verus_path = root / verus_rel
        if not (main_path.is_file() and verus_path.is_file()):
            errors.append(f"{main_rel} or {verus_rel} is missing; update VERUS_PAIRS")
            continue
        main_tables = _dep_tables(tomllib.loads(main_path.read_text()))
        verus_tables = _dep_tables(tomllib.loads(verus_path.read_text()))
        for target in sorted(set(main_tables) | set(verus_tables)):
            where = f" ({target})" if target else ""
            required = {name: spec for name, spec in main_tables.get(target, {}).items() if not _optional(spec)}
            actual = {name: spec for name, spec in verus_tables.get(target, {}).items() if name != "vstd"}
            if optional := sorted(name for name in set(required) & set(actual) if _optional(actual[name])):
                errors.append(f"{verus_rel}{where}: optional dependencies {main_rel} requires: {', '.join(optional)}")
            if missing := sorted(set(required) - set(actual)):
                errors.append(f"{verus_rel}{where}: missing dependencies from {main_rel}: {', '.join(missing)}")
            if extra := sorted(set(actual) - set(required)):
                errors.append(f"{verus_rel}{where}: extra dependencies not in {main_rel}: {', '.join(extra)}")
            for name in sorted(set(required) & set(actual)):
                want = _effective(name, required[name], workspace_deps)
                have = _effective(name, actual[name], workspace_deps)
                if want != have:
                    errors.append(f"{verus_rel}{where}: `{name}` builds with {have}, but {main_rel} with {want}")
    return errors


def check(root: Path = ROOT) -> list[str]:
    errors: list[str] = []

    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
            cwd=root,
            check=True,
            # Leave stderr on the terminal so a cargo failure explains itself.
            stdout=subprocess.PIPE,
            text=True,
        ).stdout
    )

    members = {pkg["name"] for pkg in metadata["packages"]}
    for pkg in metadata["packages"]:
        name = pkg["name"]

        # Binaries never carry a -cli suffix.
        for target in pkg["targets"]:
            if "bin" in target["kind"] and target["name"].endswith("-cli"):
                errors.append(f"{name}: binary target `{target['name']}` must not end with `-cli`")

        for dep in pkg["dependencies"]:
            dep_name = dep["name"]
            kind = dep["kind"]

            # kuic is the only QUIC stack developed here.
            if any(dep_name == p or dep_name.startswith(f"{p}-") for p in FORBIDDEN_QUIC_PREFIXES):
                if (name, dep_name, kind) not in QUIC_DEP_ALLOWLIST:
                    errors.append(f"{name}: forbidden dependency on `{dep_name}` (kind={kind or 'normal'}); use kuic")

            # kio and kixel-net stay free of MoQ protocol assumptions.
            if name in ("kio", "kio-macros", "kixel-net") and (dep_name == "hang" or dep_name.startswith("moq-")):
                errors.append(f"{name}: must remain MoQ-agnostic; cannot depend on `{dep_name}`")

            # moq-relay is media-agnostic.
            if name == "moq-relay" and kind != "dev" and dep_name in members and dep_name not in RELAY_DEP_ALLOWLIST:
                errors.append(
                    f"moq-relay: `{dep_name}` is not in RELAY_DEP_ALLOWLIST; media logic belongs in a gateway "
                    "or moq-mux, and a crate with none may join the allowlist"
                )

            # kixel-net and moq-net libraries stay runtime-agnostic (no normal tokio dependency).
            if (
                name in ("kixel-net", "moq-net")
                and kind is None
                and (dep_name == "tokio" or dep_name.startswith("tokio-"))
            ):
                errors.append(f"{name}: library must not depend on `{dep_name}`; use kio")

    # kixel-net and moq-net library sources never call tokio:: directly (unit tests use kio::test).
    for crate in ("kixel-net", "moq-net"):
        if crate != "moq-net" and crate not in members:
            continue
        crate_src = root / f"rs/{crate}/src"
        if not crate_src.is_dir():
            errors.append(f"rs/{crate}/src is missing")
        else:
            for path in sorted(crate_src.rglob("*.rs")):
                for lineno, line in enumerate(path.read_text().splitlines(), 1):
                    stripped = line.lstrip()
                    if stripped.startswith("//"):
                        continue
                    if TOKIO_CALL.search(line):
                        rel = path.relative_to(root)
                        errors.append(f"{rel}:{lineno}: {crate} library/unit tests must not call `tokio::`; use kio")

    errors.extend(verus_sync(root))
    return errors


def main() -> int:
    errors = check()
    if errors:
        for err in errors:
            print(f"error: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
