#!/usr/bin/env bash
# Exercise the real demo installers with isolated user directories and no daemon.
set -euo pipefail
demo="$1"
name="$2"
repo="$(git -C "$demo" rev-parse --show-toplevel)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$tmp/bin"
export PATH="$tmp/bin:$PATH" SYSTEMCTL="$tmp/bin/systemctl" LOG="$tmp/reloads"
export XDG_CONFIG_HOME="$tmp/xdg"
prefix="$(tr '[:lower:]' '[:upper:]' <<<"$name")"
export "${prefix}_SYSTEMD_USER_DIR=$tmp/units" "${prefix}_CONFIG_DIR=$tmp/config"
cat >"$SYSTEMCTL" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$LOG"
EOF
nix_bin="$tmp/bin/nix"
printf '#!/usr/bin/env bash\nexit 1\n' >"$nix_bin"
chmod +x "$SYSTEMCTL" "$nix_bin"

space="$tmp/repo space"
git init -q "$space"
copy="$space/${demo#"$repo"/}"
mkdir -p "$copy" "$space/demo/python"
cp -R "$demo/systemd" "$copy/"
cp -R "$repo/demo/python/systemd" "$space/demo/python/"
if "$copy/systemd/install-user-service.sh" >/dev/null 2>&1; then
    echo "installer accepted a repository path that breaks unit syntax" >&2
    exit 1
fi
if env "${prefix}_CONFIG_DIR=$tmp/%h" "$demo/systemd/install-user-service.sh" >/dev/null 2>&1; then
    echo "installer accepted a config path containing a systemd specifier" >&2
    exit 1
fi
test ! -e "$tmp/units"
test ! -e "$LOG"

env_file="$tmp/config/$name.env"
"$demo/systemd/install-user-service.sh" >"$tmp/instructions"
grep -Fxq "Before starting, write these settings to $env_file" "$tmp/instructions"
test "$(cat "$LOG")" = '--user daemon-reload'
test "$(stat -c %a "$tmp/units")" = 700
test "$(stat -c %a "$tmp/config")" = 700
for template in "$demo"/systemd/*.service; do
    unit="$tmp/units/${template##*/}"
    test "$(stat -c %a "$unit")" = 600
    grep -Fxq "Environment=${prefix}_REPO=$repo" "$unit"
    if grep -Eq '@[A-Z_]+@' "$unit"; then
        echo "installed unit retained a placeholder" >&2
        exit 1
    fi
done

root="\${${prefix}_REPO}"
command="$nix_bin develop --accept-flake-config $root --command just --justfile $root/justfile $name"
if [[ "$name" == carla ]]; then
    sim="$tmp/units/carla-sim.service"
    worker="$tmp/units/carla-worker.service"
    grep -Fxq "ExecStart=$command server" "$sim"
    grep -Fxq "EnvironmentFile=-$env_file" "$sim"
    grep -Fxq "Environment=\"CARLA_CONFIG_DIR=$tmp/config\"" "$sim"
    grep -Fxq "Environment=\"CARLA_CONFIG_DIR=$tmp/config\"" "$worker"
    # Parking is best-effort, but the worker must wait for the RPC port.
    wait_port="$command wait-port 127.0.0.1 2000 600"
    grep -Fxq "ExecStartPre=$wait_port" "$worker"
    grep -Fxq "ExecStartPost=-$wait_port" "$sim"
    grep -Fxq "ExecStartPost=-$command park" "$sim"
    if grep -E '^ExecStartPost=[^-]' "$sim"; then
        exit 1
    fi
else
    worker="$tmp/units/${name}-worker.service"
fi
grep -Fxq "ExecStart=$command worker" "$worker"
grep -Fxq "EnvironmentFile=$env_file" "$worker"

if command -v systemd-analyze >/dev/null; then
    systemd-analyze verify "$tmp/units/"*.service
fi

unset "${prefix}_CONFIG_DIR"
env_file="$XDG_CONFIG_HOME/moq/$name.env"
"$demo/systemd/install-user-service.sh" >"$tmp/instructions"
grep -Fxq "Before starting, write these settings to $env_file" "$tmp/instructions"
grep -Fxq "EnvironmentFile=$env_file" "$worker"
