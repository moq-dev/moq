#!/usr/bin/env bash
# A relay child inherits TSAN_OPTIONS but no PATH. Exercise the launcher
# without building a nightly test binary.
set -euo pipefail
[[ $(uname -s) == Linux ]] || exit 0

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
cat >"$scratch/rustc" <<'RUSTC'
#!/usr/bin/env bash
case "$1" in
    --version) echo rustc-nightly ;;
    --print) echo /unused ;;
    -vV) echo 'host: x86_64-unknown-linux-gnu' ;;
esac
RUSTC
cat >"$scratch/mbx" <<'MBX'
#!/usr/bin/env bash
printf '%s\n' "$TSAN_OPTIONS" >"$scratch/options"
MBX
chmod +x "$scratch/rustc" "$scratch/mbx"

export scratch LOCAL_SUPERVISED=1 GITHUB_ACTIONS=false TSAN_OPTIONS='' PATH="$scratch:$PATH"
# Core has no Tokio suppression and needs no external symbolizer.
LLVM_SYMBOLIZER_PATH="$scratch/missing" bash sh/rs/tsan.sh core
bash sh/rs/tsan.sh relay
symbolizer=$(tr : '\n' <"$scratch/options" | sed -n 's/^external_symbolizer_path=//p')
[[ $symbolizer == /* ]] || {
    echo 'missing absolute TSan symbolizer path' >&2
    exit 1
}
env -i "$symbolizer" --version | grep 'llvm-symbolizer'
