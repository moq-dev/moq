#!/usr/bin/env bash
set -euo pipefail
demo="$(cd "$(dirname "$0")/.." && pwd)"
exec "$demo/../../python/systemd/install-user-service.test.sh" "$demo" carla
