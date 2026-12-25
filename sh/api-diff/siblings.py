"""Print the features released crates enable on their published siblings, for `sh/api-diff/run.sh`.

Usage: python3 sh/api-diff/siblings.py INDEX_DIR < RELEASES

Each RELEASES line is `<crate> <version>`, the release whose entry `INDEX_DIR/<crate>.index`
(crates.io's sparse index) is read. Prints `<crate> <feature> <sibling>` for each feature of a
listed crate that a sibling's release turns on, privately named ones (`_*`) included: Cargo pairs
that sibling with the crate's next release, so an API behind the feature is held to compatibility
like a public one.

A dependency that cannot resolve the crate's next patch, such as an exact `=` pin, holds nothing.
Neither does a dev-dependency, nor a test, bench, or simulation hook (INTERNAL).
"""

import json
import re
import sys
from pathlib import Path

# Hooks for tests, benches, and measurements, even where a public feature forwards one.
INTERNAL = {
    "_ablation",
    "_bench",
    "_fuzz",
    "_manual",
    "_model",
    "_multipath",
    "_probe",
    "_retransmits",
    "_sim",
    "_test",
}
COMPARATOR = re.compile(r"(\^|~|=|>=|<=|>|<)?\s*(\d+)(?:\.(\d+|\*))?(?:\.(\d+|\*))?(?:[-+][0-9A-Za-z.+-]+)?")


def admits(requirement, version):
    """Whether a Cargo version requirement accepts `version`, an `(x, y, z)` release."""
    for text in requirement.split(","):
        if text.strip() == "*":
            continue
        match = COMPARATOR.fullmatch(text.strip())
        if match is None:
            raise ValueError(f"unknown version requirement {requirement!r}")
        given = [int(part) for part in match.groups()[1:] if part not in (None, "*")]
        operator = match[1] or ("=" if "*" in text else "^")
        low = pad(given)
        # The first version past every one the given parts name: 1.2 names each 1.2.x.
        past = bump(given, len(given) - 1)
        match operator:
            case "^":
                nonzero = next((i for i, part in enumerate(given) if part), len(given) - 1)
                accepted = low <= version < bump(given, nonzero)
            case "~":
                accepted = low <= version < bump(given, min(len(given) - 1, 1))
            case "=":
                accepted = low <= version < past
            case ">":
                accepted = version >= past
            case ">=":
                accepted = version >= low
            case "<":
                accepted = version < low
            case "<=":
                accepted = version < past
        if not accepted:
            return False
    return True


def pad(parts):
    return tuple((*parts, 0, 0)[:3])


def bump(parts, index):
    return pad((*parts[:index], parts[index] + 1))


def features(release):
    return {**(release.get("features") or {}), **(release.get("features2") or {})}


def forwards(release, enabled):
    """The `(dependency, feature)` pairs `release` turns on through its public features and `enabled`."""
    table = features(release)
    pending = [name for name in table if not name.startswith("_")] + sorted(enabled)
    seen, found = set(), set()
    while pending:
        name = pending.pop()
        if name in seen or name in INTERNAL:
            continue
        seen.add(name)
        for value in table.get(name, []):
            dependency, slash, feature = value.partition("/")
            if slash:
                found.add((dependency.removesuffix("?"), feature))
            elif not value.startswith("dep:"):
                pending.append(value)
    return found


def surface(releases):
    """Each crate's features that a sibling turns on, as `{crate: {feature: siblings}}`.

    `releases` maps each crate to its release's index entry.
    """
    found = {name: {} for name in releases}
    # A private feature one sibling turns on can forward another's, so repeat until nothing is new.
    grown = True
    while grown:
        grown = False
        for sibling, release in releases.items():
            forwarded = forwards(release, found[sibling])
            for dependency in release["deps"]:
                name = dependency.get("package") or dependency["name"]
                if dependency.get("kind") == "dev" or name not in releases:
                    continue
                major, minor, patch = map(int, releases[name]["vers"].split("."))
                if not admits(dependency["req"], (major, minor, patch + 1)):
                    continue
                wanted = {*dependency["features"], *(f for d, f in forwarded if d == dependency["name"])}
                # A feature the baseline lacks was enabled on a release other than it.
                for feature in (wanted & features(releases[name]).keys()) - INTERNAL:
                    siblings = found[name].setdefault(feature, set())
                    if sibling not in siblings:
                        siblings.add(sibling)
                        grown = True
    return found


def main():
    releases = {}
    for line in sys.stdin.read().splitlines():
        name, version = line.split()
        entries = map(json.loads, (Path(sys.argv[1]) / f"{name}.index").read_text().splitlines())
        releases[name] = next(entry for entry in entries if entry["vers"] == version)
    for name, enabled in sorted(surface(releases).items()):
        for feature, siblings in sorted(enabled.items()):
            print(name, feature, ",".join(sorted(siblings)))


if __name__ == "__main__":
    main()
