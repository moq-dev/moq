#!/usr/bin/env bash
set -euo pipefail
demo="$(cd "$(dirname "$0")/.." && pwd)"
exec "$demo/../../python/systemd/install-user-service.sh" "$demo" CARLA carla-sim.service carla-worker.service <<'EOF'
  MOQ_URL=https://cdn.moq.dev/demo?jwt=<token>
  CARLA_IMAGE=localhost/moq-carla:<tag printed by the moq-dev/carla build>
EOF
