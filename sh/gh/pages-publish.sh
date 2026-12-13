#!/usr/bin/env bash
# Publish a built report under DIRECTORY/ of moq's GitHub Pages site, and assemble
# the whole site in SITE for the Pages deploy.
#
#   sh/gh/pages-publish.sh DIRECTORY REPORT_DIR SITE_DIR
#
# The site is shared by every nightly report: the benchmark table (bench/), the relay
# report (relays/), and the interop reports (interop/, interop-runner/). The Pages
# bucket (sh/gh/pages-bucket.sh) keeps each one's latest render, so each writer
# replaces only its own directory there and deploys every directory, and none
# clobbers another; the workflows serialize them through the `benchmark-pages`
# concurrency group. The landing page lists whatever directories the site holds.
set -euo pipefail

if [[ $# != 3 || ! "$1" =~ ^[a-z][a-z0-9-]*$ ]]; then
    echo 'usage: pages-publish DIRECTORY REPORT_DIR SITE_DIR (DIRECTORY is one lowercase path segment)' >&2
    exit 2
fi
directory=$1
report=$(realpath "$2")
site=$(realpath -m "$3")
cd "$(git rev-parse --show-toplevel)"
source sh/gh/pages-bucket.sh

sh/gh/pages-migrate.sh
rclone sync "$report" "$bucket/site/$directory"
rclone copy "$bucket/site" "$site" --exclude "/$directory/**"
rm -rf "${site:?}/$directory"
cp -r "$report" "$site/$directory"
python3 sh/gh/bench-report.py root "$site"
