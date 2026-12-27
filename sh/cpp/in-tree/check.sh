# shellcheck shell=bash
# Sourced by the C and C++ checks from c/ and cpp/ respectively.
check_static() {
    local deps
    deps=$(otool -L "$1")
    if [[ "$deps" == *libmoq_ffi.dylib* ]]; then
        echo "Unexpected runtime dependency on the metadata library:" >&2
        echo "$deps" >&2
        exit 1
    fi
}

check_in_tree() (
    local wrapper=$1 project_dir="$2/xcode" native=$3
    # Xcode needs its own SDK, compiler and linker driver, outside the Nix shell's overrides.
    if [[ ${DEVELOPER_DIR:-} == /nix/store/* ]]; then
        unset DEVELOPER_DIR SDKROOT CC CXX LD
    fi
    # Command Line Tools alone provide a stub xcodebuild.
    if xcodebuild -version >/dev/null 2>&1; then
        cmake -G Xcode -S ../sh/cpp/in-tree -B "$project_dir" -Dwrapper="$wrapper" \
            -DMOQ_FFI_DIR="$native" -DCMAKE_BUILD_TYPE=Debug
        cmake --build "$project_dir" --target probe --config Debug
        check_static "$project_dir/Debug/probe"
    fi
)
