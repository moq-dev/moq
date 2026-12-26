#!/usr/bin/env bash
# Reject a MIGRATE.md edit outside the release cut. A breaking PR puts its
# migration note in its Impact section; the cut gathers those notes into each
# package's guide as a version section (`## 0.3 -> 0.4`, or `## 0.22` for a first
# release). A version section `release` doesn't have yet is unpublished, so the
# cut, and any fix before it ships, may write it; everything `release` has is
# published history. An edit passes when it sits inside an unpublished version
# section, removes `## Unreleased` and its notes, or touches the title and intro
# of a guide that gains an unpublished section; a guide matching `release`'s copy
# passes whole, and blank lines never count. Deleting a package deletes its
# guide, and adding one (its Cargo.toml or package.json beside the guide) brings
# its guide along.
#
# Usage: sh/migrate.sh [BASE]
#
# BASE resolves as in `quest changed`. RELEASE (default origin/release) names the
# published branch.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

base=$(quest changed --merge-base "${1:-}")
release=${RELEASE:-origin/release}

guides=()
while IFS= read -r -d '' path; do
    dir=$(dirname "$path")
    if [[ -n "$(git diff --name-only --no-renames --diff-filter=A "$base" -- "$path")" &&
        -n "$(git diff --name-only --no-renames --diff-filter=A "$base" -- "$dir/Cargo.toml" "$dir/package.json")" ]]; then
        continue
    fi
    guides+=("$path")
done < <(git diff --name-only --no-renames --diff-filter=d -z "$base" -- ':(glob)**/MIGRATE.md')

((${#guides[@]})) || exit 0

if ! git rev-parse --verify -q "$release^{commit}" >/dev/null; then
    echo "error: $release is missing, so published MIGRATE.md sections are unknown; fetch it:" >&2
    echo "       git fetch origin +refs/heads/release:refs/remotes/origin/release" >&2
    exit 1
fi

python3 -I - "$base" "$release" "${guides[@]}" <<'EOF'
import re
import subprocess
import sys

base, release, *guides = sys.argv[1:]
VERSION = re.compile(r"^## .*\d")


def show(ref, path):
    out = subprocess.run(["git", "show", f"{ref}:{path}"], capture_output=True, text=True)
    return out.stdout.splitlines() if out.returncode == 0 else None


def heading(lines, index):
    for line in reversed(lines[: index + 1]):
        if line.startswith("## "):
            return line
    return None


edited = []
for path in guides:
    with open(path) as file:
        new = file.read().splitlines()
    old = show(base, path) or []
    published = show(release, path)
    if published == new:
        continue
    published = {line for line in published or [] if line.startswith("## ")}

    def unpublished(line):
        return line is not None and VERSION.match(line) and line not in published

    diff = subprocess.run(
        ["git", "diff", "--no-renames", "-U0", base, "--", path], capture_output=True, text=True, check=True
    ).stdout
    added, removed = [], []
    for match in re.finditer(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@", diff, re.M):
        start, count = int(match[1]), int(match[2] or 1)
        removed += range(start - 1, start - 1 + count)
        start, count = int(match[3]), int(match[4] or 1)
        added += range(start - 1, start - 1 + count)

    added = [i for i in added if new[i].strip()]
    removed = [i for i in removed if old[i].strip()]
    cut = any(unpublished(new[i]) for i in added)
    allowed = all(
        unpublished(h) or (h is None and cut) for h in (heading(new, i) for i in added)
    ) and all(
        h == "## Unreleased" or unpublished(h) or (h is None and cut) for h in (heading(old, i) for i in removed)
    )
    if not allowed:
        edited.append(path)

if edited:
    print("error: only the release cut edits MIGRATE.md, but the branch edits published sections of:", file=sys.stderr)
    for path in edited:
        print(f"       {path}", file=sys.stderr)
    print("       revert them and put the migration note in the PR's Impact section instead", file=sys.stderr)
    sys.exit(1)
EOF
