#!/usr/bin/env bash
# Generate a rootless Podman CDI spec whose hook path stays valid.
set -euo pipefail

state_dir="${XDG_STATE_HOME:-$HOME/.local/state}/moq"
cdi_dir="${XDG_CONFIG_HOME:-$HOME/.config}/cdi"

mkdir -p "$cdi_dir"

# The CDI spec embeds the hook's absolute path. A bare `nix shell` leaves that
# path unrooted, so a later Nix GC breaks every container start. The out-link is
# both the stable path written into the spec and the GC root that keeps it alive.
#
# Without Nix, the distro's own toolkit already has a stable path.
if command -v nix >/dev/null 2>&1; then
    toolkit="$state_dir/nvidia-container-toolkit"
    hook="$toolkit/bin/nvidia-ctk"
    mkdir -p "$state_dir"
    nix build --out-link "$toolkit" nixpkgs#nvidia-container-toolkit
elif ! hook="$(command -v nvidia-ctk)"; then
    echo "carla: neither nix nor nvidia-ctk found; install nvidia-container-toolkit." >&2
    exit 1
fi

tmp="$(mktemp "$cdi_dir/nvidia.XXXXXX.yaml")"
trap 'rm -f "$tmp"' EXIT
"$hook" cdi generate \
    --mode=nvml \
    --nvidia-cdi-hook-path="$hook" \
    --output="$tmp"
mv "$tmp" "$cdi_dir/nvidia.yaml"
trap - EXIT

printf 'carla: wrote %s with hook %s\n' "$cdi_dir/nvidia.yaml" "$hook" >&2
