#!/usr/bin/env bash
set -euo pipefail
demo="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=demo/carla/sim/env.sh
source "$demo/env.sh"
exec "$demo/../../python/python.sh" "$demo" carla "$@"
