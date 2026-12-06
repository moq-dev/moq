#!/usr/bin/env python3
"""Enforce Rust crate boundaries, naming, Verus manifest sync, and auth Scope wire parity.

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

# moq-relay is media-agnostic: payload and media logic belong in gateways or moq-mux.
MEDIA_CRATES = {
    "hang",
    "moq-audio",
    "moq-loc",
    "moq-msf",
    "moq-mux",
    "moq-transcode",
    "moq-video",
}

# Verus proof workspaces mirror their parent crate's non-optional dependencies.
VERUS_PAIRS = (
    ("rs/kio/Cargo.toml", "rs/kio/verify/Cargo.toml"),
    ("rs/moq-net/Cargo.toml", "rs/moq-net/verify-verus/Cargo.toml"),
)

TOKIO_CALL = re.compile(r"\btokio::")


def _rust_struct_fields(source: str, struct_name: str) -> set[str] | None:
    match = re.search(rf"pub(?:\(crate\))?\s+struct\s+{re.escape(struct_name)}\s*\{{([^}}]*)\}}", source, re.S)
    if not match:
        return None
    fields: set[str] = set()
    for line in match.group(1).splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("//") or stripped.startswith("#"):
            continue
        m = re.match(r"(?:pub(?:\([^)]*\))?\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\s*:", stripped)
        if m:
            fields.add(m.group(1))
    return fields


def _ts_scope_schema_fields(source: str) -> set[str] | None:
    match = re.search(
        r"export\s+const\s+ScopeSchema\b.*?z\.strictObject\(\s*\{(.*?)\}\s*\)",
        source,
        re.S,
    )
    if not match:
        return None
    fields: set[str] = set()
    for line in match.group(1).splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("//") or stripped.startswith("/*") or stripped.startswith("*"):
            continue
        m = re.match(r"([a-zA-Z_][a-zA-Z0-9_]*)\s*:", stripped)
        if m:
            fields.add(m.group(1))
    return fields


def _dep_tables(manifest: dict) -> dict[str, dict]:
    """Each dependency table keyed by its target (`""` for plain `[dependencies]`)."""
    tables = {"": manifest.get("dependencies", {})}
    for target, spec in manifest.get("target", {}).items():
        if "dependencies" in spec:
            tables[target] = spec["dependencies"]
    return tables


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
            required = {
                name: spec
                for name, spec in main_tables.get(target, {}).items()
                if not (isinstance(spec, dict) and spec.get("optional"))
            }
            actual = {name: spec for name, spec in verus_tables.get(target, {}).items() if name != "vstd"}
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


def scope_parity(root: Path) -> list[str]:
    """Rust moq-auth wire::Scope and JS @moq/auth ScopeSchema expose the same wire JSON fields."""
    errors: list[str] = []
    rs_wire = root / "rs/moq-auth/src/wire.rs"
    js_claims = root / "js/auth/src/claims.ts"
    rs_fields = _rust_struct_fields(rs_wire.read_text(), "Scope") if rs_wire.is_file() else None
    js_fields = _ts_scope_schema_fields(js_claims.read_text()) if js_claims.is_file() else None
    if rs_fields is None:
        errors.append("rs/moq-auth/src/wire.rs: could not locate `struct Scope` for JS wire parity check")
    elif js_fields is None:
        errors.append("js/auth/src/claims.ts: could not locate `ScopeSchema` strictObject for Rust wire parity check")
    else:
        rs_only = sorted(rs_fields - js_fields)
        js_only = sorted(js_fields - rs_fields)
        if rs_only:
            errors.append(
                "moq-auth/js-auth Scope wire drift: Rust wire::Scope has fields missing from "
                f"js/auth ScopeSchema: {', '.join(rs_only)}"
            )
        if js_only:
            errors.append(
                "moq-auth/js-auth Scope wire drift: js/auth ScopeSchema has fields missing from "
                f"Rust wire::Scope: {', '.join(js_only)}"
            )

    return errors


def check(root: Path = ROOT) -> list[str]:
    errors: list[str] = []

    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
            cwd=root,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    )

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

            # kio stays free of MoQ protocol assumptions.
            if name in ("kio", "kio-macros") and (dep_name == "hang" or dep_name.startswith("moq-")):
                errors.append(f"{name}: must remain MoQ-agnostic; cannot depend on `{dep_name}`")

            # moq-relay is media-agnostic.
            if name == "moq-relay" and dep_name in MEDIA_CRATES:
                errors.append(f"moq-relay: must remain media-agnostic; cannot depend on `{dep_name}`")

            # moq-net library stays runtime-agnostic (no normal tokio dependency).
            if name == "moq-net" and kind is None and (dep_name == "tokio" or dep_name.startswith("tokio-")):
                errors.append(f"moq-net: library must not depend on `{dep_name}`; use kio")

    # moq-net library sources never call tokio:: directly (unit tests use kio::test).
    moq_net_src = root / "rs/moq-net/src"
    if not moq_net_src.is_dir():
        errors.append("rs/moq-net/src is missing")
    else:
        for path in sorted(moq_net_src.rglob("*.rs")):
            for lineno, line in enumerate(path.read_text().splitlines(), 1):
                stripped = line.lstrip()
                if stripped.startswith("//"):
                    continue
                if TOKIO_CALL.search(line):
                    rel = path.relative_to(root)
                    errors.append(f"{rel}:{lineno}: moq-net library/unit tests must not call `tokio::`; use kio")

    errors.extend(verus_sync(root))
    errors.extend(scope_parity(root))
    return errors


def main() -> int:
    # `--scope` runs only the auth Scope parity, for the JS checks that skip the Rust lint.
    errors = scope_parity(ROOT) if sys.argv[1:] == ["--scope"] else check()
    if errors:
        for err in errors:
            print(f"error: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
