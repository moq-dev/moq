#!/usr/bin/env python3
"""Set or check the shared release minor (enforced from the first cut) and each Rust version group's minor."""

import argparse
import contextlib
import json
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from datetime import date
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SEMVER = r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"


def version(value):
    if not re.fullmatch(SEMVER, value):
        raise ValueError(f"expected a stable MAJOR.MINOR.PATCH version, got {value!r}")
    return tuple(map(int, value.split(".")))


def replace(text, pattern, value):
    """Change exactly one captured version, preserving surrounding formatting."""
    matches = list(re.finditer(pattern, text, re.MULTILINE | re.DOTALL))
    if len(matches) != 1:
        raise ValueError(f"expected one version matching {pattern!r}, found {len(matches)}")
    match = matches[0]
    return text[: match.start(1)] + value + text[match.end(1) :]


@dataclass
class Package:
    ecosystem: str
    name: str
    current: str
    path: Path
    library: bool = True
    dependencies: set[str] = field(default_factory=set)

    @property
    def key(self):
        return self.ecosystem, self.name


# These wrappers have one independently owned version. Generated FFI packages
# take their version from the Rust crate and must not be edited here.
WRAPPERS = {
    "python": ("moq-rs", "py/moq-rs/pyproject.toml", r'(?s:\[project\]\n(?:(?!\n\[).)*?\nversion = ")([^"\n]+)'),
    "swift": ("moq", "swift/VERSION", r"^([^\n]+)$"),
    "kotlin": ("moq", "kt/gradle.properties", r"^moq\.version=([^\n]+)$"),
    "go": ("moq", "go/wrapper/VERSION", r"^([^\n]+)$"),
    "c": ("moq", "c/moq/VERSION", r"^([^\n]+)$"),
    "cpp": ("moq", "cpp/moq/VERSION", r"^([^\n]+)$"),
}


# Published wrappers must resolve bindings from the cut's minor. Their local
# workspace/path substitutions would otherwise hide a stale registry constraint.
FFI_REQUIREMENTS = (
    ("py/moq-rs/pyproject.toml", r'"moq-ffi ([^"\n]+)"', "~= {version}"),
    ("kt/moq/build.gradle.kts", r'^val MOQ_FFI_RANGE = "([^"\n]+)"$', "[{version},0.{next_minor})"),
)


def captured(text, pattern):
    matches = list(re.finditer(pattern, text, re.MULTILINE | re.DOTALL))
    if len(matches) != 1:
        raise ValueError(f"expected one value matching {pattern!r}, found {len(matches)}")
    return matches[0][1]


def run(root, *args):
    return subprocess.run(args, cwd=root, check=True, text=True, capture_output=True).stdout


def cargo_metadata(root):
    return json.loads(run(root, "cargo", "metadata", "--no-deps", "--format-version", "1", "--frozen"))


def packages(root, metadata=None):
    metadata = cargo_metadata(root) if metadata is None else metadata
    members = set(metadata["workspace_members"])
    rust = [p for p in metadata["packages"] if p["id"] in members and p["publish"] != []]
    names = {Path(p["manifest_path"]).parent.resolve(): p["name"] for p in rust}
    result = []
    for p in rust:
        result.append(
            Package(
                "rust",
                p["name"],
                p["version"],
                Path(p["manifest_path"]),
                any(set(t["kind"]) - {"bin", "example", "test", "bench", "custom-build"} for t in p["targets"]),
                {
                    names[Path(d["path"]).resolve()]
                    for d in p["dependencies"]
                    if d["kind"] != "dev" and d.get("path") and Path(d["path"]).resolve() in names
                },
            )
        )
    workspace = json.loads((root / "package.json").read_text())["workspaces"]
    for path in sorted({p / "package.json" for pattern in workspace for p in root.glob(pattern)}):
        p = json.loads(path.read_text())
        if p.get("private") or "release" not in p.get("scripts", {}):
            continue
        result.append(
            Package(
                "npm",
                p["name"],
                p["version"],
                path,
                dependencies=set(p.get("dependencies", {}))
                | set(p.get("optionalDependencies", {}))
                | set(p.get("peerDependencies", {})),
            )
        )
    for ecosystem, (name, path, pattern) in WRAPPERS.items():
        path = root / path
        matches = list(re.finditer(pattern, path.read_text(), re.MULTILINE))
        if len(matches) != 1:
            raise ValueError(f"{path}: expected one version")
        value = matches[0][1]
        if ecosystem == "go":
            value += ".0"
        result.append(Package(ecosystem, name, value, path))
    for package in result:
        version(package.current)
    return result


def exemptions(config):
    """Packages off the shared minor: named exemptions plus every Rust version group's members."""
    named = {(ecosystem, name) for ecosystem, names in config["exemptions"].items() for name in names}
    groups = config.get("groups", {}).get("rust", {})
    return named | {("rust", name) for names in groups.values() for name in names}


def eligible(packages, config):
    known = {p.key for p in packages}
    exempt = exemptions(config)
    if stale := exempt - known:
        raise ValueError(f"exemptions name missing published packages: {sorted(stale)}")
    selected = {p.key for p in packages if p.key not in exempt and version(p.current)[:2] != (0, 0)}
    # Promotion follows normal/build dependencies, including optional and target
    # dependencies, transitively. Binary-only Rust dependents expose no library API.
    while True:
        promoted = {
            (p.ecosystem, name)
            for p in packages
            if p.key in selected and p.library
            for name in p.dependencies
            if (p.ecosystem, name) in known and (p.ecosystem, name) not in exempt
        }
        following = selected | promoted
        if following == selected:
            return [p for p in packages if p.key in selected]
        selected = following


def lock_pattern(package, root):
    if package.ecosystem == "npm":
        path = package.path.parent.relative_to(root).as_posix()
        return "bun.lock", rf'^    "{re.escape(path)}": \{{\n(?:(?!^    \}},).)*?"version": "([^"\n]+)'
    return "uv.lock", r'(?s:\[\[package\]\]\nname = "moq-rs"\nversion = ")([^"\n]+)'


def lock_version(root, package):
    path, pattern = lock_pattern(package, root)
    matches = list(re.finditer(pattern, (root / path).read_text(), re.MULTILINE | re.DOTALL))
    if len(matches) != 1:
        raise ValueError(f"{path}: expected one workspace version for {package.name}")
    return matches[0][1]


def published_versions(metadata):
    members = set(metadata["workspace_members"])
    return {p["name"]: p["version"] for p in metadata["packages"] if p["id"] in members and p["publish"] != []}


def check_groups(config, metadata, held=None):
    """Each named group of Rust crates shares its own minor, off the shared one; patches stay independent.

    `held` maps a group to its members' versions before another group's repair. Such a
    group may keep its minor drift while its versions are unchanged, so drifted groups
    can be repaired one at a time; every other error still fails.
    """
    held = held or {}
    groups = config.get("groups", {})
    if unknown := set(groups) - {"rust"}:
        raise ValueError(f"version groups support only rust, got {sorted(unknown)}")
    groups = groups.get("rust", {})
    if not groups:
        return
    named = set(config["exemptions"].get("rust", []))
    versions = published_versions(metadata)
    names = [n for group in groups.values() for n in group]
    errors = [f"{n} is in more than one version group" for n in sorted({n for n in names if names.count(n) > 1})]
    remaining = {}
    for group, names in sorted(groups.items()):
        if not names:
            errors.append(f"version group {group}: has no members")
        elif missing := sorted(set(names) - set(versions)):
            errors.append(f"version group {group}: names missing or unpublished crates {missing}")
        elif listed := sorted(set(names) & named):
            errors.append(f"version group {group}: drop {listed} from exemptions.rust; membership already exempts them")
        elif len({".".join(versions[n].split(".")[:2]) for n in names}) != 1:
            found = ", ".join(f"{n} {versions[n]}" for n in names)
            drift = f"version group {group}: members must share a minor, found {found}"
            if held.get(group) == {n: versions[n] for n in names}:
                remaining[group] = f"{drift}; repair it next with just version --group {group}"
            else:
                errors.append(drift)
    if errors:
        raise ValueError("\n".join(errors))
    for drift in remaining.values():
        print(drift, file=sys.stderr)
    print(f"version groups: {', '.join(sorted(set(groups) - set(remaining)))} each share a minor")


# The release cycle's phase, which the API diff reads: `additive` denies breaks.
PHASES = (None, "additive", "breaking")


def check(root, config, held=None):
    if config["phase"] not in PHASES:
        raise ValueError(f"invalid phase {config['phase']!r}: expected one of {PHASES}")
    minor = config["minor"]
    metadata = cargo_metadata(root) if config.get("groups") or minor is not None else None
    if config.get("groups"):
        check_groups(config, metadata, held)
    if minor is None:
        print("shared version: disabled until the release cut runs just version")
        return
    if not re.fullmatch(r"0\.[1-9][0-9]*", minor):
        raise ValueError(f"invalid shared minor: {minor!r}")
    inventory = packages(root, metadata)
    selected = eligible(inventory, config)
    errors = []
    for p in selected:
        if ".".join(map(str, version(p.current)[:2])) != minor:
            errors.append(f"{p.ecosystem} {p.name}: {p.current} must join {minor}.x")
        if p.ecosystem in ("npm", "python") and lock_version(root, p) != p.current:
            errors.append(f"{p.name}: lockfile version differs from {p.current}")
    pin = (root / "cpp/moq/FFI_VERSION").read_text().strip()
    if pin and (not re.fullmatch(SEMVER, pin) or not pin.startswith(f"{minor}.")):
        errors.append(f"cpp/moq/FFI_VERSION: {pin!r} must use {minor}.x")
    for path, pattern, template in FFI_REQUIREMENTS:
        requirement = captured((root / path).read_text(), pattern)
        expected = template.format(version="VERSION", next_minor=int(minor.split(".")[1]) + 1)
        match = re.fullmatch(re.escape(expected).replace("VERSION", f"({SEMVER})"), requirement)
        if match is None or ".".join(map(str, version(match[1])[:2])) != minor:
            errors.append(f"{path}: FFI requirement {requirement!r} must use {minor}.x")
    if errors:
        raise ValueError("\n".join(errors))
    print(f"shared version: {len(selected)} packages on {minor}.x (patches independent)")


def standalone_locks(root):
    """Tracked lockfiles of Cargo projects outside the workspace, such as demos and benches."""
    tracked = run(root, "git", "ls-files", "*Cargo.lock").split()
    return [root / path for path in tracked if path != "Cargo.lock" and (root / path).with_name("Cargo.toml").exists()]


def format_json(value):
    """JSON as biome formats it: tab indents, with an array of scalars on one line."""
    text = json.dumps(value, indent="\t")

    def inline(match):
        line = "[" + re.sub(r",\n\s*", ", ", match.group(1)) + "]"
        return line if len(line) <= 100 else match.group(0)

    return re.sub(r"\[\n\s*([^\[\]{}]*?)\n\s*\]", inline, text) + "\n"


def bump(root, config, target):
    major, minor, patch = version(target)
    if major != 0 or minor == 0 or patch != 0:
        raise ValueError("a shared cut must be 0.MINOR.0 with a nonzero minor")
    metadata = cargo_metadata(root)
    selected = eligible(packages(root, metadata), config)
    if any(version(p.current) > (major, minor, patch) for p in selected):
        raise ValueError("the cut must not downgrade any package; choose a newer minor")
    # Prepare every text edit before release-plz mutates anything. Lockfile edits
    # touch only workspace versions, preserving the dependency graph and audits.
    edits = {}
    for p in selected:
        if p.ecosystem == "rust":
            continue
        text = p.path.read_text()
        if p.ecosystem == "npm":
            pattern = r'^\s*"version": "([^"\n]+)"'
        else:
            pattern = WRAPPERS[p.ecosystem][2]
        edits[p.path] = replace(text, pattern, f"{major}.{minor}" if p.ecosystem == "go" else target)
        if p.ecosystem in ("npm", "python"):
            if lock_version(root, p) != p.current:
                raise ValueError(f"{p.name}: lockfile version differs from {p.current}")
            path, pattern = lock_pattern(p, root)
            path = root / path
            edits[path] = replace(edits.get(path, path.read_text()), pattern, target)
    for path, pattern, template in FFI_REQUIREMENTS:
        path = root / path
        requirement = template.format(version=target, next_minor=minor + 1)
        edits[path] = replace(edits.get(path, path.read_text()), pattern, requirement)
    # The new minor's native archives cannot exist until after the cut.
    if config["minor"] != f"{major}.{minor}":
        edits[root / "cpp/moq/FFI_VERSION"] = ""
        edits[root / "cpp/moq/FFI_SHA256.json"] = "{}\n"
    with restoring(root, metadata, edits) as changelogs:
        set_rust(root, [p.name for p in selected if p.ecosystem == "rust"], target, changelogs)
        for path, text in edits.items():
            path.write_text(text)
        config = {**config, "minor": f"{major}.{minor}"}
        check(root, config)
        # Activate enforcement only after every ecosystem passed validation.
        (root / "version.json").write_text(format_json(config))


def bump_group(root, config, group, target):
    major, minor, patch = version(target)
    if patch != 0:
        raise ValueError("a group's new minor must be MAJOR.MINOR.0")
    names = config.get("groups", {}).get("rust", {}).get(group)
    if names is None:
        raise ValueError(f"no rust version group named {group!r}")
    metadata = cargo_metadata(root)
    current = {p["name"]: version(p["version"]) for p in metadata["packages"] if p["name"] in names}
    if any(v[:2] > (major, minor) for v in current.values()):
        raise ValueError(f"version group {group}: {target} must not be below any member's minor")
    # Members already on the target minor keep their patch, so a drifted group can
    # catch up to its newest member.
    behind = sorted(n for n, v in current.items() if v[:2] < (major, minor))
    if not behind:
        raise ValueError(f"version group {group}: every member is already on {major}.{minor}")
    # Other groups may already have drifted; each is repaired by its own run, so only
    # their drift exactly as found here may remain, and the final check rejects it.
    versions = published_versions(metadata)
    groups = config["groups"]["rust"]
    held = {g: {n: versions.get(n) for n in members} for g, members in groups.items() if g != group}
    with restoring(root, metadata, {}) as changelogs:
        set_rust(root, behind, target, changelogs)
        check(root, config, held)


@contextlib.contextmanager
def restoring(root, metadata, edits):
    """Restore every file a version change can touch if it fails partway."""
    paths = {root / "Cargo.toml", root / "Cargo.lock", root / "version.json", *edits, *standalone_locks(root)}
    manifests = {
        p["name"]: Path(p["manifest_path"]) for p in metadata["packages"] if p["id"] in metadata["workspace_members"]
    }
    changelogs = {name: path.with_name("CHANGELOG.md") for name, path in manifests.items()}
    paths.update(manifests.values())
    paths.update(changelogs.values())
    originals = {path: path.read_bytes() if path.exists() else None for path in paths}
    try:
        yield changelogs
    except BaseException:
        for path, original in originals.items():
            if original is None:
                path.unlink(missing_ok=True)
            else:
                path.write_bytes(original)
        raise


def stamp_changelog(path, name, target, today):
    if not path.exists():
        return
    text = path.read_text()
    unreleased = re.search(r"^## \[Unreleased\][ \t]*$", text, re.MULTILINE)
    if not unreleased:
        return
    rest = text[unreleased.end() :]
    entries = re.split(r"^## ", rest, maxsplit=1, flags=re.MULTILINE)[0]
    if not entries.strip():
        return
    versions = re.findall(r"^## \[(\d+\.\d+\.\d+)\]", rest, re.MULTILINE)
    if target in versions:
        return
    heading = f"## [{target}]"
    if versions:
        heading += f"(https://github.com/moq-dev/moq/compare/{name}-v{versions[0]}...{name}-v{target})"
    path.write_text(f"{text[: unreleased.end()]}\n\n{heading} - {today}{rest}")


def set_rust(root, names, target, changelogs):
    """Set crate versions and every workspace requirement on them with release-plz."""
    if not names:
        return
    # Older release-plz, such as a non-Nix one ahead on PATH, leaves versions unset without failing.
    found = run(root, "release-plz", "--version").split()[-1]
    if version(found) < (0, 4, 1):
        raise ValueError(f"release-plz {found} is older than 0.4.1; use the Nix dev shell's")
    # set-version otherwise renames the last release heading, including published
    # history, and refuses crates without a changelog. Stamp only pending entries ourselves.
    scratch = root / ".tmp"
    scratch.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch, prefix="version-") as temporary:
        config_path = Path(temporary) / "release-plz.toml"
        config_path.write_text("[workspace]\nchangelog_update = false\n")
        run(root, "release-plz", "set-version", "--config", str(config_path), *[f"{n}@{target}" for n in names])
    today = date.today()
    for name in names:
        stamp_changelog(changelogs[name], name, target, today)
    sync_locks(root, dict.fromkeys(names, target))


def sync_locks(root, versions):
    """Edit path entries without resolving the standalone projects' dependencies."""
    for lock in standalone_locks(root):
        text = original = lock.read_text()
        for name, target in versions.items():
            pattern = rf'^\[\[package\]\]\nname = "{re.escape(name)}"\nversion = "([^"\n]+)"\n(?!source = )'
            if re.search(pattern, text, re.MULTILINE):
                text = replace(text, pattern, target)
        if text != original:
            lock.write_text(text)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "target",
        nargs="?",
        help="0.MINOR.0 for a cut, sync-locks to refresh standalone Cargo.lock files, or omit to check",
    )
    parser.add_argument("--group", help="advance this Rust version group's lagging members to target's minor")
    parser.add_argument("--root", type=Path, default=ROOT, help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        root = args.root.resolve()
        if args.target == "sync-locks" and not args.group:
            metadata = cargo_metadata(root)
            sync_locks(root, {p["name"]: p["version"] for p in metadata["packages"]})
            return 0
        config = json.loads((root / "version.json").read_text())
        if args.group:
            if not args.target:
                raise ValueError("--group needs a target version")
            bump_group(root, config, args.group, args.target)
        elif args.target:
            bump(root, config, args.target)
        else:
            check(root, config)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(f"shared version: {error}", file=sys.stderr)
        if isinstance(error, subprocess.CalledProcessError):
            print(error.stderr, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
