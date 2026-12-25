#!/usr/bin/env bash
# Install the demo's user units and print its settings from stdin.
set -euo pipefail

demo="$1"
prefix="$2"
shift 2
name="$(tr '[:upper:]' '[:lower:]' <<<"$prefix")"
repo="$(git -C "$demo" rev-parse --show-toplevel)"
units_var="${prefix}_SYSTEMD_USER_DIR"
config_var="${prefix}_CONFIG_DIR"
unit_dir="${!units_var:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}"
env_dir="${!config_var:-${XDG_CONFIG_HOME:-$HOME/.config}/moq}"
env_file="$env_dir/$name.env"
systemctl_bin="${SYSTEMCTL:-systemctl}"

# EnvironmentFile requires an absolute path and expands specifiers and globs.
if [[ ! "$env_dir" =~ ^/[[:alnum:]._/@+\ -]+$ ]]; then
    echo "service install: unsupported config path: $env_dir" >&2
    exit 1
fi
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

for unit in "$@"; do
    template="$(<"$demo/systemd/$unit")"
    template="${template//@${prefix}_REPO@/$repo}"
    template="${template//@NIX_BIN@/$nix_bin}"
    template="${template//@ENV_DIR@/$env_dir}"
    template="${template//@ENV_FILE@/$env_file}"
    install -m 0600 /dev/null "$unit_dir/$unit"
    printf '%s\n' "$template" >"$unit_dir/$unit"
done

"$systemctl_bin" --user daemon-reload

cat <<EOF
$prefix user services installed from $repo

Before starting, write these settings to $env_file

EOF
cat
cat <<EOF

The token is a demo-project JWT scoped to publish $name and subscribe
viewer/$name. For local development, MOQ_URL=http://localhost:4443 needs
no token.

Then run
  just $name service-enable
EOF
