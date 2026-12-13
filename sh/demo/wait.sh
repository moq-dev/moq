#!/usr/bin/env bash
set -euo pipefail
umask 077
exec "$(dirname "$0")/../xtask" harness wait "$@" 600
