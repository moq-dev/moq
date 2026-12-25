#!/usr/bin/env bash
set -euo pipefail
demo="$(cd "$(dirname "$0")" && pwd)"
# No carla.env there, so a developer's own is never read.
export CARLA_CONFIG_DIR=/dev/null
exec "$demo/../../python/python.test.sh" "$demo"
