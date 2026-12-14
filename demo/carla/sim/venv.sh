#!/usr/bin/env bash
set -euo pipefail
demo="$(cd "$(dirname "$0")" && pwd)"
exec "$demo/../../python/venv.sh" "$demo"
