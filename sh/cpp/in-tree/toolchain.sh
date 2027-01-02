#!/usr/bin/env bash
# Run from c/ or cpp/ before configuring a source build. CMake remembers
# absolute tool paths, even when a new dev shell puts other tools on PATH.
set -euo pipefail

build=moq/build
stamp=$build/.nix-toolchain
identity=$(
    set -e
    # Queue checkouts are clean. Hash the indexed paths and blobs together:
    # CMake can keep a removed target's executable or a cached find_program.
    git -C .. ls-files --stage -z -- '*CMakeLists.txt' '*.cmake' '*.in' \
        sh/c/check.sh sh/cpp/check.sh sh/cpp/in-tree/toolchain.sh sh/build-ffi.sh \
        .cargo/config.toml rs/libmoq/native-libs/ | git hash-object --stdin
    for tool in cc c++ "${CC:-cc}" "${CXX:-c++}" cmake make ninja pkg-config uniffi-bindgen-cpp; do
        path=$(command -v "$tool")
        realpath "$path"
    done
    printf '%q\n' "${CMAKE_GENERATOR:-}" "${PKG_CONFIG_PATH:-}" \
        "${NIX_CFLAGS_COMPILE:-}" "${NIX_LDFLAGS:-}" "${CFLAGS:-}" "${CXXFLAGS:-}" "${LDFLAGS:-}" \
        "${CMAKE_C_FLAGS:-}" "${CMAKE_CXX_FLAGS:-}"
)
if [[ ! -f "$stamp" || "$(<"$stamp")" != "$identity" ]]; then
    rm -rf "$build"
    mkdir -p "$build"
    printf '%s\n' "$identity" >"$stamp"
fi

# A restored Rust archive can predate the last link. Reuse the objects but
# always link the consumers against this group's moq-ffi.
for dir in "$build"/test*; do
    [[ -d "$dir" ]] || continue
    find "$dir" -type f \( -perm -100 -o -perm -010 -o -perm -001 \) -delete
done
