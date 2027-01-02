# shellcheck shell=bash disable=SC2154
# The language bindings over moq-ffi and libmoq.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# maturin bundles rs/moq-ffi into the moq-ffi wheel, and the other bindings
# generate from it, built by the `cargo build-ffi` alias in .cargo/config.toml.
# Each binding's check also compiles its doc samples, and py, go, and cpp build
# or type-check their interop client. Python, Kotlin, and Swift
# render through the rs/uniffi-bindgen generator fork. kt, swift, go, and cpp
# C, C++, Kotlin, and Go share the dispatcher ffi lane and the absolute
# target/ffi build directory before reading libmoq_ffi.so. Swift keeps its
# platform-specific build. py takes target/ffi-testing for its testing,openh264
# build.
#
# The active wrappers (py, c, cpp) gate every rs/moq-ffi change. The frozen ones
# (kt, swift, go) select only on their own trees: a full gate, Nightly's
# suite-native.yml (Go, Kotlin), and platform.yml (Swift) catch a moq-ffi change
# that breaks them.
module py '^(sdk/|py/|test/interop/clients/python/|sh/py/|pyproject\.toml$|uv\.lock$|rs/moq-ffi/|rs/uniffi-bindgen/|doc/lib/py/|doc/lib/samples\.sh$)' \
    tools='uv' compiles=check
# The C package links libmoq's native-libs lists, and the C++ package's FFI
# pin. Both packages format with sh/clang-format.sh and root .clang-format.
module c '^(sdk/|\.cargo/config\.toml$|sh/build-ffi\.sh$|c/|sh/c/|sh/cpp/in-tree/|sh/clang-format\.sh$|\.clang-format$|rs/moq-ffi/|rs/libmoq/native-libs/|cpp/moq/FFI_VERSION$|cpp/moq/cmake/moq-ffi\.cmake$)' \
    tools='cargo cmake cc c++ pkg-config uniffi-bindgen-cpp clang-format' compiles=check lane=ffi fix
# The package links libmoq's native-libs lists, and compiles its doc samples.
module cpp '^(sdk/|\.cargo/config\.toml$|sh/build-ffi\.sh$|cpp/moq/|test/interop/clients/cpp/|sh/cpp/|sh/clang-format\.sh$|\.clang-format$|rs/moq-ffi/|rs/libmoq/native-libs/|doc/lib/cpp/|doc/lib/samples\.sh$)' \
    tools='cargo cmake c++ uniffi-bindgen-cpp clang-format' compiles=check lane=ffi fix
module kt '^(sdk/|\.cargo/config\.toml$|sh/build-ffi\.sh$|kt/|sh/kt/|doc/lib/kt/|doc/lib/samples\.sh$)' \
    tools='cargo gradle java ktfmt' compiles=check lane=ffi fix
# swift needs no tools: it skips off macOS by design, and platform.yml is its
# real gate. Every Linux dev shell carries its formatter (see flake.nix), so
# flake.lock selects it and the queue checks a formatter bump.
module swift '^(sdk/|\.cargo/config\.toml$|sh/build-ffi\.sh$|flake\.lock$|swift/|sh/swift/|doc/lib/swift/|doc/lib/samples\.sh$)' \
    fix
module go '^(sdk/|\.cargo/config\.toml$|sh/build-ffi\.sh$|go/|test/interop/clients/go/|sh/go/|doc/lib/go/|doc/lib/samples\.sh$)' \
    tools='cargo go uniffi-bindgen-go' compiles=check lane=ffi fix

# A check's own build already installed the test features.
test_py() {
    if [[ "$verb" == check ]]; then
        # The cached py task includes pytest, so a hit has no separate build to consume.
        cached || run just py pytest
    else
        run just py test
    fi
}
check_py() { if cached; then task --only py; else run just py check; fi; }
check_kt() { if cached; then task --only kt; else run just kt check; fi; }
check_c() { if cached; then task --only c; else run just c check; fi; }
check_cpp() { if cached; then task --only cpp; else run just cpp check; fi; }
check_go() { if cached; then task --only go; else run just go check; fi; }
