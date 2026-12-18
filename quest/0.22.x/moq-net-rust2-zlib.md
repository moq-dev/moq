# [S] Switch moq-net DEFLATE framing from flate2 to rust2-zlib

## Goal

`moq-net`'s DEFLATE framing (`rs/moq-net/src/model/flate.rs`) uses `kixel-ai/rust2`'s Rust-native `zlib-rs` streaming crate instead of `flate2`, dropping `flate2` from workspace manifests while preserving the `draft-lcurley-moq-flate` wire format, browser WASM support, and native heap accounting.

Non-goals: wire format or public API changes.

## Plan

Follows the 2026-12-13 maintainer decision in `kixel-ai/rust2#1764` and `quest/m4/zlib/` ([kixel-ai/rust2#1774](https://github.com/kixel-ai/rust2/pull/1774)), which replaces `flate2` with a `rust2-web`-style crate running `zlib-rs` directly on native/WASI and a standalone `zlib-rs` WASM module behind `#[wasm_bindgen]` global imports on `wasm32-unknown-unknown`.

Guidance:

1. Replace `flate2::{Compress, Decompress, FlushCompress, FlushDecompress, Status}` in `rs/moq-net/src/model/flate.rs` and `rs/moq-net/src/model/flate/test.rs` (including `slices_fit_the_bound`'s `window_bits = 9` encoders and `a_final_block_is_malformed`'s `Finish` check) with the published `rust2` zlib streaming `Encoder`/`Decoder` API (`Format::Raw`, `Level`, `WindowBits`, `CompressFlush`, `DecompressFlush`, `Step`, `Status::StreamEnd`, `reset`, `total_in`/`total_out`).
2. Drop `flate2` from `rs/moq-net/Cargo.toml`, `rs/moq-net/verify-verus/Cargo.toml`, and root `Cargo.toml`, refresh the standalone `rs/moq-net/verify-verus/Cargo.lock`, and run `cargo hakari generate` and `just rs cargo-nix`.
3. Under the recommended embedded WASM option in `rust2`, instantiation is lazy and synchronous on first `Encoder::new`/`Decoder::new`, requiring no browser startup `init()` call; only wire `init(source)` if `rust2` instead adopts the external `.wasm` asset option.
4. Preserve the `draft-lcurley-moq-flate` wire format (raw DEFLATE, shared per-group window, stripped `00 00 ff ff` sync-flush tail, bounded 1-byte zip-bomb probe, `StreamEnd` rejection) and native `ENCODER_HEAP`/`DECODER_HEAP` accounting; verify native, WASM, and interop tests pass.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rust2: `quest/m3/verify-first-release-cut.md` completes the zlib cutover and publishes a usable `rust2-zlib` version to crates.io (check `kixel-ai/rust2`'s `quest/m3/verify-first-release-cut.md` and confirm `rust2-zlib` is actually available on crates.io before migrating).

## Closes

- [#11623](https://github.com/moq-dev/moq/issues/11623)
