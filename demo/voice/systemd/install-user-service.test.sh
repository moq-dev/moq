#!/usr/bin/env bash
# Offline regression for the rootless Voice AI systemd installer.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(git -C "$here" rev-parse --show-toplevel)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$tmp/bin"
cat >"$tmp/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >"${VOICE_SYSTEMCTL_LOG:?}"
EOF
cat >"$tmp/bin/nix" <<'EOF'
#!/usr/bin/env bash
exit 1
EOF
chmod +x "$tmp/bin/systemctl" "$tmp/bin/nix"
nix_bin="$tmp/bin/nix"

space_repo="$tmp/repo space"
git init -q "$space_repo"
cp -R "$here" "$space_repo/systemd"
if VOICE_SYSTEMD_USER_DIR="$tmp/space-units" \
    VOICE_CONFIG_DIR="$tmp/space-config" \
    PATH="$tmp/bin:$PATH" \
    SYSTEMCTL="$tmp/bin/systemctl" \
    bash "$space_repo/systemd/install-user-service.sh" >"$tmp/space.out" 2>&1; then
    echo "installer accepted a repository path that breaks unit syntax" >&2
    exit 1
fi
grep -Fq 'unsupported repository path' "$tmp/space.out"

VOICE_SYSTEMD_USER_DIR="$tmp/units" \
    VOICE_CONFIG_DIR="$tmp/config" \
    VOICE_SYSTEMCTL_LOG="$tmp/systemctl.log" \
    PATH="$tmp/bin:$PATH" \
    SYSTEMCTL="$tmp/bin/systemctl" \
    bash "$here/install-user-service.sh" >"$tmp/install.out"

grep -Fxq '  MOQ_URL=https://cdn.moq.pro/<project>?jwt=<token>' "$tmp/install.out"
grep -Fq 'scoped to publish voice and subscribe' "$tmp/install.out"
grep -Fq 'viewer/voice. For local development, MOQ_URL=http://localhost:4443 needs' "$tmp/install.out"
test "$(stat -c %a "$tmp/units")" = 700
test "$(stat -c %a "$tmp/config")" = 700
test "$(stat -c %a "$tmp/units/voice-demo.service")" = 600
grep -Fq "Environment=VOICE_REPO=$repo" "$tmp/units/voice-demo.service"
grep -Fxq "ExecStart=$nix_bin develop --accept-flake-config \${VOICE_REPO} --command just --justfile \${VOICE_REPO}/justfile voice worker" "$tmp/units/voice-demo.service"
grep -Fq 'EnvironmentFile=%E/moq/voice.env' "$tmp/units/voice-demo.service"
if grep -Fq '@VOICE_REPO@' "$tmp/units/voice-demo.service" ||
    grep -Fq '@NIX_BIN@' "$tmp/units/voice-demo.service"; then
    echo "installed unit retained a placeholder" >&2
    exit 1
fi
grep -Fxq -- '--user daemon-reload' "$tmp/systemctl.log"

if command -v systemd-analyze >/dev/null; then
    systemd-analyze verify "$tmp/units/voice-demo.service"
fi

printf 'Voice AI user service installer test: ok\n'
