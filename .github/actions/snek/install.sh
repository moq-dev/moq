#!/usr/bin/env bash
# Install the snek release snek.toml pins into a directory: install.sh DIR
#
# For hosts outside the nix dev shell: the action beside this, and .oss-scanner/Dockerfile.
# SHA256SUMS is the release's own, so a tag bumped without it fails.
set -euo pipefail

mkdir -p "$1"
dir=$(cd "$1" && pwd)
cd "$(dirname "${BASH_SOURCE[0]}")"

program=snek
format=tar.gz
case "$(uname -s) $(uname -m)" in
    "Linux x86_64") platform=x86_64-linux ;;
    "Linux aarch64") platform=aarch64-linux ;;
    "Darwin arm64") platform=aarch64-darwin ;;
    MINGW*" x86_64") platform=x86_64-windows program=snek.exe format=zip ;;
    *) echo "error: snek has no release for $(uname -s) $(uname -m)" >&2 && exit 1 ;;
esac

tag=$(sed -n 's/^pins = { "\(snek-v[0-9.]*\)" = .*/\1/p' ../../../snek.toml)
: "${tag:?snek.toml pins no snek release}"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
archive=snek-$platform.$format
curl -fsSL -o "$work/$archive" "https://github.com/kixel-ai/snek/releases/download/$tag/$archive"
# An archive the list lacks leaves no line to check, which sha256sum refuses.
grep " $archive\$" SHA256SUMS | (cd "$work" && sha256sum -c -)
case "$format" in
    # Windows ships bsdtar, which reads ZIP. Git Bash shadows it with GNU tar and lacks unzip.
    zip) "$SYSTEMROOT/System32/tar.exe" -xf "$work/$archive" -C "$dir" "$program" ;;
    tar.gz) tar -xzf "$work/$archive" -C "$dir" "$program" ;;
esac
"$dir/$program" --version
