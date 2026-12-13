# shellcheck shell=bash
# Sourced by the Pages publishers: point rclone at the bucket holding the nightly reports.
#
# The public pages-moq-dev bucket in Backblaze B2 holds what the Pages site is built from:
#   bench/history.json  every nightly benchmark point (sh/gh/bench-report.py `record`)
#   site/DIRECTORY/     each writer's latest rendered report, which every deploy assembles
# It answers https://f005.backblazeb2.com/file/pages-moq-dev/<path> to anyone.
#
# Environment:
#   PAGES_BUCKET  rclone path of the bucket (default b2:pages-moq-dev); tests pass a local directory
#   PAGES_B2_ACCESS_KEY_ID, PAGES_B2_SECRET_ACCESS_KEY  the default b2: remote's write key

bucket=${PAGES_BUCKET:-b2:pages-moq-dev}
if [[ $bucket == b2:* ]]; then
    : "${PAGES_B2_ACCESS_KEY_ID:?is required}" "${PAGES_B2_SECRET_ACCESS_KEY:?is required}"
    export RCLONE_CONFIG_B2_TYPE=s3 RCLONE_CONFIG_B2_PROVIDER=Other
    export RCLONE_CONFIG_B2_ENDPOINT=https://s3.us-east-005.backblazeb2.com RCLONE_CONFIG_B2_REGION=us-east-005
    export RCLONE_CONFIG_B2_ACCESS_KEY_ID=$PAGES_B2_ACCESS_KEY_ID
    export RCLONE_CONFIG_B2_SECRET_ACCESS_KEY=$PAGES_B2_SECRET_ACCESS_KEY
    # The key writes files but cannot create buckets, which rclone tries first.
    export RCLONE_CONFIG_B2_NO_CHECK_BUCKET=true
fi
