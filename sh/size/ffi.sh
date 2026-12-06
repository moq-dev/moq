#!/usr/bin/env bash
# Build the release moq-ffi for each target (default: the host) and report the raw and deflated
# bytes of each library it ships, the numbers Nightly tracks per target.
set -euo pipefail
cd "$(dirname "$0")/../.."
out=.tmp/ffi-size
rm -rf "$out"
targets=("$@")
if [[ ${#targets[@]} -eq 0 ]]; then
    targets=("$(rustc -vV | sed -n 's/^host: //p')")
fi
for target in "${targets[@]}"; do
    rs/moq-ffi/build.sh --target "$target" --output "$out" >&2
done
printf '%12s %12s  %s\n' raw deflated library
for target in "${targets[@]}"; do
    libs=()
    while IFS= read -r lib; do libs+=("$lib"); done < <(find "$out" -path "*-$target/lib/*" \( -name '*.so' -o -name '*.dylib' -o -name '*.dll' \))
    if [[ ${#libs[@]} -eq 0 ]]; then
        echo "no moq-ffi shared library for $target under $out" >&2
        exit 1
    fi
    python3 sh/size/release.py "${libs[@]}"
done
