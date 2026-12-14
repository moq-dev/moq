#!/usr/bin/env bash
set -euo pipefail
demo="$(cd "$(dirname "$0")/.." && pwd)"
exec "$demo/../python/systemd/install-user-service.sh" "$demo" VOICE voice-demo.service <<'EOF'
  MOQ_URL=https://cdn.moq.pro/<project>?jwt=<token>
  DEEPGRAM_API_KEY=<key>
  OPENAI_API_KEY=<key>
  CARTESIA_API_KEY=<key>
EOF
