#!/usr/bin/env bash
# Install the Voice AI demo worker as a rootless systemd user service.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(git -C "$here" rev-parse --show-toplevel)"
unit_dir="${VOICE_SYSTEMD_USER_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}"
env_dir="${VOICE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/moq}"
systemctl_bin="${SYSTEMCTL:-systemctl}"

if [[ ! "$repo" =~ ^/[A-Za-z0-9._/-]+$ ]]; then
    echo "service install: unsupported repository path: $repo" >&2
    exit 1
fi
nix_bin="$(command -v nix)" || {
    echo "service install: nix is not available in PATH" >&2
    exit 1
}
if [[ ! "$nix_bin" =~ ^/[A-Za-z0-9._/-]+$ ]]; then
    echo "service install: unsupported nix path: $nix_bin" >&2
    exit 1
fi

install -d -m 0700 "$unit_dir" "$env_dir"

template="$(<"$here/voice-demo.service")"
template="${template//@VOICE_REPO@/$repo}"
template="${template//@NIX_BIN@/$nix_bin}"
install -m 0600 /dev/null "$unit_dir/voice-demo.service"
printf '%s\n' "$template" >"$unit_dir/voice-demo.service"

"$systemctl_bin" --user daemon-reload

cat <<EOF
Voice AI demo user service installed from:
  $repo

Before starting, write the relay and provider settings to:
  $env_dir/voice.env

  MOQ_URL=https://cdn.moq.pro/<project>?jwt=<token>
  DEEPGRAM_API_KEY=<key>
  OPENAI_API_KEY=<key>
  CARTESIA_API_KEY=<key>

The token is a demo-project JWT scoped to publish voice and subscribe
viewer/voice. For local development, MOQ_URL=http://localhost:4443 needs
no token.

Then run:
  just voice service-enable
EOF
