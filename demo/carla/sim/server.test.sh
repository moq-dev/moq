#!/usr/bin/env bash
# Offline regression for the CARLA container lifecycle contract.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# Read no settings of the developer's own, from the environment or carla.env.
for var in "${!CARLA_@}"; do
    unset "$var"
done
export CARLA_CONFIG_DIR="$tmp/settings"
export CARLA_NVIDIA_VERSION_FILE="$tmp/version"

mkdir -p "$tmp/bin" "$tmp/config/cdi" "$CARLA_CONFIG_DIR"
cat >"$tmp/bin/podman" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$@" >"${CARLA_TEST_PODMAN_ARGS:?}"
env >"$CARLA_TEST_PODMAN_ARGS.env"
EOF
chmod +x "$tmp/bin/podman"

: >"$tmp/config/cdi/nvidia.yaml"
if PATH="$tmp/bin:$PATH" CARLA_CDI_SPEC="$tmp/config/cdi/nvidia.yaml" bash "$here/server.sh" >"$tmp/empty.out" 2>&1; then
    echo "empty CDI spec unexpectedly accepted" >&2
    exit 1
fi
grep -Fq 'just carla cdi' "$tmp/empty.out"

touch "$tmp/device"
# The fixtures mirror nvidia-ctk's layout: entries are YAML list items, the
# hook's path is a bare key under `- hookName:`.
printf -- '- hostPath: %s\n  path: %s\n' "$tmp/device" "$tmp/missing/nvidia-ctk" >"$tmp/config/cdi/nvidia.yaml"
if PATH="$tmp/bin:$PATH" CARLA_CDI_SPEC="$tmp/config/cdi/nvidia.yaml" bash "$here/server.sh" >"$tmp/stale.out" 2>&1; then
    echo "stale CDI hook unexpectedly accepted" >&2
    exit 1
fi
grep -Fq 'just carla cdi' "$tmp/stale.out"

touch "$tmp/bin/nvidia-ctk"
chmod +x "$tmp/bin/nvidia-ctk"
printf -- '- hostPath: %s\n  path: %s\n' "$tmp/device" "$tmp/bin/nvidia-ctk" >"$tmp/config/cdi/nvidia.yaml"
PATH="$tmp/bin:$PATH" \
    CARLA_CDI_SPEC="$tmp/config/cdi/nvidia.yaml" \
    XDG_RUNTIME_DIR="$tmp/run" \
    CARLA_TEST_PODMAN_ARGS="$tmp/podman.args" \
    bash "$here/server.sh"

# NixOS's declarative CDI generator emits JSON instead of nvidia-ctk's default
# YAML. It receives the same stale-path validation before the launcher uses it.
cat >"$tmp/config/cdi/nvidia.yaml" <<EOF
{
  "containerEdits": {
    "mounts": [
      {
        "hostPath": "$tmp/device"
      }
    ],
    "hooks": [
      {
        "path": "$tmp/bin/nvidia-ctk"
      }
    ]
  }
}
EOF
PATH="$tmp/bin:$PATH" \
    CARLA_CDI_SPEC="$tmp/config/cdi/nvidia.yaml" \
    XDG_RUNTIME_DIR="$tmp/run" \
    CARLA_TEST_PODMAN_ARGS="$tmp/podman.args" \
    bash "$here/server.sh"

grep -Fxq -- '--rm' "$tmp/podman.args"
grep -Fxq -- '--replace' "$tmp/podman.args"
grep -Fxq -- '--device' "$tmp/podman.args"
grep -Fxq -- 'nvidia.com/gpu=all' "$tmp/podman.args"
grep -Fxq -- 'docker.io/carlasim/carla:0.9.16' "$tmp/podman.args"
# The launcher owns both the executable and quality. An image entrypoint must
# not silently append experimental flags or lower the graphics preset.
grep -Fxq -- '--entrypoint' "$tmp/podman.args"
grep -Fxq -- '-quality-level=Epic' "$tmp/podman.args"
# The engine must be container PID 1 so SIGTERM reaches it; the image's
# CarlaUE4.sh wrapper would swallow it.
grep -Fxq -- '/workspace/CarlaUE4/Binaries/Linux/CarlaUE4-Linux-Shipping' "$tmp/podman.args"
if grep -Fq 'CarlaUE4.sh' "$tmp/podman.args"; then
    echo "server.sh runs the engine through the image's wrapper script" >&2
    exit 1
fi

# The bridge listens in a directory the worker shares, as the same user, at the
# path the worker defaults to.
grep -Fxq -- '--userns=keep-id' "$tmp/podman.args"
grep -Fxq -- "$tmp/run/carla-bridge:$tmp/run/carla-bridge" "$tmp/podman.args"
grep -Fxq -- "-moq-bridge-socket=$tmp/run/carla-bridge/bridge.sock" "$tmp/podman.args"
[[ "$(stat -c %a "$tmp/run/carla-bridge")" == 700 ]]

export CARLA_CDI_SPEC="$tmp/config/cdi/nvidia.yaml" CARLA_TEST_PODMAN_ARGS="$tmp/podman.args"
export XDG_RUNTIME_DIR="$tmp/run"
unset MOQ_URL
server() {
    rm -f "$tmp/podman.args" "$tmp/podman.args.env"
    env "$@" PATH="$tmp/bin:$PATH" bash "$here/server.sh" 2>"$tmp/server.err"
}
refused() {
    if server "$@"; then
        echo "server.sh accepted: $*" >&2
        exit 1
    fi
    # Refused before any container could start.
    test ! -e "$tmp/podman.args"
}
has() {
    grep -Fxq -- "$1" "$tmp/podman.args"
}

# The old driver is still installed. EGL libraries have unrelated versions.
touch "$tmp"/{libcuda.so.570.124.06,libnvidia-ml.so.570.124.06,libnvidia-egl-gbm.so.1.1.4,libcuda.so.1}
driver_spec() {
    printf -- '- hostPath: %s\n' "$tmp/libcuda.so.$1" "$tmp/libnvidia-ml.so.$2" \
        "$tmp/libnvidia-egl-gbm.so.1.1.4" "$tmp/libcuda.so.1" >"$tmp/driver.yaml"
    printf '  path: %s\n' "$tmp/bin/nvidia-ctk" >>"$tmp/driver.yaml"
}
driver_spec 570.124.06 570.124.06
cat >"$tmp/version" <<'EOF'
NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  570.124.06  Release Build
GCC version: gcc version 14.2.0
EOF
server CARLA_CDI_SPEC="$tmp/driver.yaml"
touch "$tmp/libcuda.so.550.90.07" "$tmp/libnvidia-ml.so.550.90.07"
for lib in libcuda libnvidia-ml; do
    if [[ "$lib" == libcuda ]]; then
        driver_spec 550.90.07 570.124.06
    else
        driver_spec 570.124.06 550.90.07
    fi
    refused CARLA_CDI_SPEC="$tmp/driver.yaml"
    grep -Fq "$lib.so.550.90.07" "$tmp/server.err"
    grep -Fq 'just carla cdi' "$tmp/server.err"
done
printf 'GCC version: gcc version 14.2.0\n' >"$tmp/version"
refused CARLA_CDI_SPEC="$tmp/driver.yaml"
grep -Fq 'cannot read NVIDIA driver version' "$tmp/server.err"
rm "$tmp/version"
server CARLA_CDI_SPEC="$tmp/driver.yaml"

mkdir -m 755 "$tmp/target"
ln -s "$tmp/target" "$tmp/link"
refused CARLA_BRIDGE_DIR="$tmp/link"
refused CARLA_BRIDGE_DIR="$tmp/link/"
[[ "$(stat -c %a "$tmp/target")" == 755 ]]
refused CARLA_BRIDGE_DIR="$tmp/device"

# Stop-post uses the launcher's name even when startup checks would fail.
grep -Fxq 'ExecStopPost=-@CARLA_REPO@/demo/carla/sim/server.sh --cleanup' "$here/systemd/carla-sim.service"
cleanup() {
    PATH="$tmp/bin:$PATH" CARLA_CDI_SPEC="$tmp/missing" "$here/server.sh" --cleanup
    diff -u <(printf '%s\n' rm --force --ignore -- "$1") "$tmp/podman.args"
}
cleanup carla
printf 'CARLA_NAME=other\n' >"$CARLA_CONFIG_DIR/carla.env"
cleanup other
CARLA_NAME=override cleanup override
rm "$CARLA_CONFIG_DIR/carla.env"

server CARLA_QUALITY_LEVEL=Low
has '-quality-level=Low'
server CARLA_QUALITY_LEVEL=Epic
has '-quality-level=Epic'
# The bridge's log filter reaches the container: podman reads the value of a
# bare --env NAME from its own environment, and sets nothing when it is unset.
server RUST_LOG=info,moq_video=debug
grep -Fx -A1 -- '--env' "$tmp/podman.args" | grep -Fxq RUST_LOG
grep -Fxq 'RUST_LOG=info,moq_video=debug' "$tmp/podman.args.env"

for level in low Medium 'Low -extra'; do
    refused CARLA_QUALITY_LEVEL="$level"
    grep -Fq 'must be Low or Epic' "$tmp/server.err"
done

# carla.env is data. Sourcing it would run each of these commands, and the last
# line also has no newline.
cat >"$CARLA_CONFIG_DIR/carla.env" <<EOF
# CARLA_IMAGE=commented
; CARLA_IMAGE=commented

MOQ_URL=https://example.com/?a=1&touch=/tmp/pwn&touch\${IFS}$tmp/pwned;touch $tmp/pwned
\$(touch $tmp/pwned)
CARLA_IMAGE=first
CARLA_IMAGE = "localhost/moq-carla:pinned"
CARLA_NAME='a \$(touch $tmp/pwned) \`touch $tmp/pwned\`'
CARLA_PORT=2001&touch $tmp/pwned
CARLA_BRIDGE_DIR=$tmp/shared dir
EOF
printf 'CARLA_QUALITY_LEVEL=Low' >>"$CARLA_CONFIG_DIR/carla.env"
server
test ! -e "$tmp/pwned"
has 'localhost/moq-carla:pinned'
# shellcheck disable=SC2016 # The name is literal: nothing expanded it.
has 'a $(touch '"$tmp/pwned"') `touch '"$tmp/pwned"'`'
has "-carla-rpc-port=2001&touch $tmp/pwned"
has '-quality-level=Low'
has "-moq-bridge-socket=$tmp/shared dir/bridge.sock"
if grep -Eq '^(MOQ_URL|touch)=' "$tmp/podman.args.env"; then
    echo "server.sh read more than CARLA_* from carla.env" >&2
    exit 1
fi

# The caller wins, even with an empty value, which means the default.
server CARLA_IMAGE=mine CARLA_QUALITY_LEVEL='' CARLA_BRIDGE_DIR="$tmp/override"
has mine
has '-quality-level=Epic'
has "$tmp/override:$tmp/override"

# The default config directory, without CARLA_CONFIG_DIR.
mkdir -p "$tmp/xdg"
cp -R "$CARLA_CONFIG_DIR" "$tmp/xdg/moq"
server -u CARLA_CONFIG_DIR XDG_CONFIG_HOME="$tmp/xdg"
has 'localhost/moq-carla:pinned'

# The worker's launcher loads the same file, so the two agree on the socket.
mkdir -p "$tmp/demo/carla/sim" "$tmp/demo/python"
cp "$here/python.sh" "$here/env.sh" "$tmp/demo/carla/sim/"
cat >"$tmp/demo/python/python.sh" <<'EOF'
#!/usr/bin/env bash
printf '%s|%s\n' "$CARLA_BRIDGE_DIR" "${MOQ_URL-unset}"
EOF
chmod +x "$tmp/demo/python/python.sh"
test "$("$tmp/demo/carla/sim/python.sh")" = "$tmp/shared dir|unset"
test "$(CARLA_BRIDGE_DIR=/mine "$tmp/demo/carla/sim/python.sh")" = '/mine|unset'

# Syntax this cannot read as systemd would is an error, not a stock image.
for line in 'export CARLA_IMAGE=x' 'CARLA_IMAGE' 'CARLA_IMAGE="x' 'CARLA_IMAGE=x"y"' "CARLA_IMAGE=x\\"; do
    printf '# header\n%s\n' "$line" >"$CARLA_CONFIG_DIR/carla.env"
    refused
    grep -Fq "$CARLA_CONFIG_DIR/carla.env:2:" "$tmp/server.err"
done

# cdi.sh, on a PATH holding only what it runs, so this host's nix cannot leak in.
mkdir "$tmp/tools"
for tool in bash mkdir mktemp mv rm; do
    ln -s "$(command -v "$tool")" "$tmp/tools/$tool"
done
cdi() {
    env PATH="$tmp/tools" XDG_CONFIG_HOME="$tmp/cdi" XDG_STATE_HOME="$tmp/state" \
        bash "$here/cdi.sh" 2>"$tmp/cdi.err"
}
spec="$tmp/cdi/cdi/nvidia.yaml"
if cdi; then
    echo "cdi.sh ran without nix or nvidia-ctk" >&2
    exit 1
fi
grep -Fq 'neither nix nor nvidia-ctk' "$tmp/cdi.err"

# A stand-in nvidia-ctk writes its own path and arguments as the spec.
cat >"$tmp/tools/nvidia-ctk" <<'EOF'
#!/usr/bin/env bash
for arg in "$@"; do
    case "$arg" in --output=*) output="${arg#--output=}" ;; esac
done
printf '%s\n' "$0" "$@" >"$output"
EOF
chmod +x "$tmp/tools/nvidia-ctk"
cdi
grep -Fxq "$tmp/tools/nvidia-ctk" "$spec"
grep -Fxq -- "--nvidia-cdi-hook-path=$tmp/tools/nvidia-ctk" "$spec"
test ! -e "$tmp/state"

# With nix, its rooted toolkit wins over the distro's.
cat >"$tmp/tools/nix" <<EOF
#!/usr/bin/env bash
test "\$1 \$2 \$4" = 'build --out-link nixpkgs#nvidia-container-toolkit' || exit 1
mkdir -p "\$3/bin"
printf '#!/usr/bin/env bash\nsource "%s"\n' "$tmp/tools/nvidia-ctk" >"\$3/bin/nvidia-ctk"
"$(command -v chmod)" +x "\$3/bin/nvidia-ctk"
EOF
chmod +x "$tmp/tools/nix"
cdi
rooted="$tmp/state/moq/nvidia-container-toolkit/bin/nvidia-ctk"
grep -Fxq "$rooted" "$spec"
grep -Fxq -- "--nvidia-cdi-hook-path=$rooted" "$spec"

printf 'CARLA server lifecycle test: ok\n'
