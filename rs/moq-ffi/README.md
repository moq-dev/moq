[![Documentation](https://docs.rs/moq-ffi/badge.svg)](https://docs.rs/moq-ffi)
[![Crates.io](https://img.shields.io/crates/v/moq-ffi.svg)](https://crates.io/crates/moq-ffi)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-ffi

UniFFI bindings for Media over QUIC (MoQ).

This crate powers the native language bindings via [UniFFI](https://mozilla.github.io/uniffi-rs/): active wrappers for Python (`py/`), C++ (`cpp/moq/`), and generated C (`c/moq/`), plus maintenance-only wrappers for Swift (`swift/`), Kotlin (`kt/`), and Go (`go/`). All exported async methods must be called from an appropriate async context.

Optional Cargo features: `openh264` (software H.264 encode fallback) and `testing` (in-process test helpers).

## Building

```bash
cargo build --release --package moq-ffi
```

### iOS

```bash
cargo build --release --package moq-ffi --target aarch64-apple-ios
cargo build --release --package moq-ffi --target aarch64-apple-ios-sim
```

### Android

```bash
cargo ndk -t arm64-v8a build --release --package moq-ffi
```

## Generating bindings

After building, generate language bindings with the `uniffi-bindgen` package, from the repository root. Kotlin's renames live in `rs/moq-ffi/uniffi-kotlin.toml`, so its command passes `--config`.

The library extension depends on your platform: `.dylib` (macOS/iOS), `.so` (Linux/Android), `.dll` (Windows).

```bash
cargo run --package uniffi-bindgen --features cli -- generate --library target/release/libmoq_ffi.{dylib,so} --language kotlin --config rs/moq-ffi/uniffi-kotlin.toml --out-dir out/
cargo run --package uniffi-bindgen --features cli -- generate --library target/release/libmoq_ffi.{dylib,so} --language swift --out-dir out/
cargo run --package uniffi-bindgen --features cli -- generate --library target/release/libmoq_ffi.{dylib,so} --language python --out-dir out/
```

## Architecture

```text
moq-ffi (this crate)
├── lib.rs          - Library entry, UniFFI scaffolding, and version/implementation info
├── ffi.rs          - FFI runtime and async cancellation helpers
├── session.rs      - Client, server, session lifecycle, stats, and bandwidth
├── origin.rs       - Origin, routes, claims, discovery, and following
├── producer.rs     - Broadcast, track, and group producers
├── consumer.rs     - Broadcast, track, and group consumers
├── datagram.rs     - Unreliable datagram tracks
├── demand.rs       - Subscriber demand and refresh signaling
├── auth.rs         - Credentials, grants, and in-band token renewal
├── bandwidth.rs    - Send allocator and receive viewer bandwidth sharing
├── identity.rs     - Publisher identities
├── media.rs        - Hang catalog, encoded media tracks, and container import
├── json.rs         - JSON snapshot, stream, and sliding-window tracks
├── audio.rs        - Raw PCM audio encoding and decoding
├── video.rs        - Raw pixel video encoding and decoding
├── join.rs         - Subscription ranges and live join configuration
├── server.rs       - Incoming session listener and admission
├── log.rs          - Native log level configuration
├── android.rs      - Android JNI/MediaCodec initialization
└── error.rs        - Structured error, retry, and protocol error types
```
