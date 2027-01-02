#!/usr/bin/env bash
set -euo pipefail

# Compile the same wrapper sources on Linux and macOS. The Apple package
# distributes an XCFramework, but here we can link the host cdylib directly.
build=$1
lib=$2
mkdir -p "$build"
case "$(uname)" in
    Darwin) ext=dylib ;;
    Linux)
        ext=so
        if command -v nix >/dev/null; then
            # The client's runpath points into the toolchain, so root it for the whole run.
            # The leading dot keeps the toolchain out of the uploaded failure artifact.
            toolchain=$(nix build --out-link "$build/.nix-interop-swift" --print-out-paths '.#interop-swift^out')
            export PATH="$toolchain/bin:$PATH"
        fi
        ;;
    *)
        echo "unsupported Swift host" >&2
        exit 1
        ;;
esac
bash sh/build-ffi.sh
cp "$lib/libmoq_ffi.$ext" "$build/"
cargo run --locked --bin uniffi-bindgen --features cli -- \
    generate --library "$build/libmoq_ffi.$ext" --language swift --no-format --out-dir "$build"
mv "$build/moqFFI.modulemap" "$build/module.modulemap"
# Let Xcode find the SDK that matches its compiler outside the Nix shell.
if [[ "$ext" == dylib ]]; then unset SDKROOT DEVELOPER_DIR; fi

swiftc -I "$build" -parse-as-library -emit-module -emit-object -module-name MoqFFI "$build/moq.swift" -o "$build/MoqFFI.o"
swiftc -I "$build" -parse-as-library -emit-module -emit-object -whole-module-optimization -module-name Moq \
    swift/Sources/Moq/*.swift -o "$build/Moq.o"
swiftc -I "$build" -L "$build" -lmoq_ffi -Xlinker -rpath -Xlinker "$build" \
    "$build/MoqFFI.o" "$build/Moq.o" test/interop/clients/swift/main.swift -o "$build/interop"
