#!/usr/bin/env bash
# Record a night's prepared benchmark reports in the stored history, render the
# table from it, and assemble the Pages site in SITE.
#
#   sh/gh/bench-publish.sh REPORTS SITE
#
# REPORTS is `bench-report.py prepare`'s output. The checkout is the nightly's
# commit; a source without a point for it failed tonight.
set -euo pipefail

if [[ $# != 2 ]]; then
    echo 'usage: benchmark-publish REPORTS SITE' >&2
    exit 2
fi
reports=$(realpath "$1")
site=$(realpath -m "$2")
cd "$(git rev-parse --show-toplevel)"
source sh/gh/pages-bucket.sh

sh/gh/pages-migrate.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
commit=$(git rev-parse HEAD)
rclone copyto "$bucket/bench/history.json" "$work/history.json"
python3 sh/gh/bench-report.py record "$work/history.json" "$reports/report.json" \
    --commit "$commit" --timestamp "$(git log -1 --format=%cI "$commit")"
python3 sh/gh/bench-report.py index "$work/history.json" "$work/bench" --commit "$commit" --paired "$reports/paired.json"
# The history lands before the site, so a failed deploy still keeps tonight's points.
rclone copyto "$work/history.json" "$bucket/bench/history.json"
sh/gh/pages-publish.sh bench "$work/bench" "$site"
