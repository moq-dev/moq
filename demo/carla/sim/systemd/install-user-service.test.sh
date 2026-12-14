#!/usr/bin/env bash
set -euo pipefail
demo="$(cd "$(dirname "$0")/.." && pwd)"
exec "$(dirname "$0")/../../../python/systemd/install-user-service.test.sh" "$demo" carla
