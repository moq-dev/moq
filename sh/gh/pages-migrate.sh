#!/usr/bin/env bash
# Seed the Pages bucket from the gh-pages branch once, before any writer reads it.
#
#   sh/gh/pages-migrate.sh
#
# Temporary: delete with the gh-pages branch (/quest/0.22.0/ci-report-history-storage.md).
# Every Pages writer runs this first inside the `benchmark-pages` concurrency group,
# so the first one after the cutover copies gh-pages' final state and the rest skip it.
# The `migrated` marker, naming the gh-pages commit copied, is written last.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
source sh/gh/pages-bucket.sh

# A plain assignment lets `set -e` stop on a failed listing, so empty means the marker is absent.
marker=$(rclone lsf --files-only --include /migrated "$bucket")
[[ -z $marker ]] || exit 0

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git fetch --depth=1 origin gh-pages
commit=$(git rev-parse FETCH_HEAD)
mkdir "$work/pages"
git archive "$commit" | tar -x -C "$work/pages"

python3 sh/gh/bench-report.py migrate "$work/history.json" "$work"/pages/bench/{costs,rates}/data.js
rm "$work"/pages/bench/{costs,rates}/data.js
rclone copyto "$work/history.json" "$bucket/bench/history.json"
for directory in "$work"/pages/*/; do
    rclone sync "$directory" "$bucket/site/$(basename "$directory")"
done
echo "$commit" >"$work/migrated"
rclone copyto "$work/migrated" "$bucket/migrated"
echo "seeded $bucket from gh-pages at $commit"
