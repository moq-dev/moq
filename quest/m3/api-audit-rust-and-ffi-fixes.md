# [M] Non-breaking Rust and FFI fixes from the pre-0.22 API audit

## Goal

Fix the non-breaking correctness, validation, and leak bugs uncovered by the pre-`0.22.0` API audit across `moq-msf`, `moq-ffi`, `cpp/moq`, `moq-mux`, `moq-audio`, `hang`, `moq-archive`, `moq-auth`, and `moq-json` without blocking the `0.22.0` cut.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit): ✅ keep breaking API changes in [m2/api-audit](/quest/m2/api-audit/README.md) and place non-breaking bug and validation fixes in `m3` (rejected: bundling non-breaking fixes into `m2`; dropping non-breaking fixes).

Items:

1. **`rs/moq-msf/src/lib.rs`:** replace the `#[cfg(debug_assertions)]` `panic!` on reserved root-key collision in `Catalog::serialize` (which silently emits duplicate JSON keys in release builds) with a runtime `serde::ser::Error` in all builds (matching `rs/hang/src/catalog/root.rs`).
2. **`rs/moq-ffi/src/audio.rs`:** catch and skip single-packet `moq_audio::Error::Decode` errors in `ConsumerInner::next()` instead of killing the audio stream (matching `rs/libmoq/src/audio.rs`).
3. **`cpp/moq/include/moq/moq.hpp`:** fix `Awaiter::~Awaiter()` so `state_->continuation` is always cleared once same-thread resumption completes, preventing a `shared_ptr<State>` reference-cycle leak on every suspended `co_await`.
4. **`rs/moq-mux/src/sync.rs`:** fix `sync::Producer` storing a fixed 3-element `parts: [Part; KINDS]` array that silently clobbers an earlier track when a second track of the same `Kind` is added.
5. **`rs/moq-mux` and `rs/moq-json` guard and lock consistency:** align `Guard::drop` behavior on panic unwind and publish failure across `moq_json::snapshot::Guard`, `moq_mux::catalog::Guard`, and `moq_mux::container::Guard` (do not publish half-mutated catalogs while unwinding), and align mutex-poisoning handling across `moq_json::{snapshot,stream,window}`.
6. **`rs/moq-audio/src/encode/encoder.rs`:** report `Error::Misaligned { got, expected }` in samples (matching `Format::from_interleaved_f32`) instead of bytes.
7. **`rs/hang/src/catalog/{video/projection.rs,audio/layout.rs}`:** run `.check()` during `Projection::serialize` and `AudioConfig::serialize` so catalogs that `Deserialize` rejects cannot be serialized.
8. **`rs/moq-archive/src/producer/mod.rs`:** do not silently return `Ok(())` when `TRACKS` fails with `NotFound`.
9. **`rs/moq-auth/src/grant.rs` & `key.rs`:** validate `Grant::root` and `Grant::mounts` inside `Grant::validate`, and reject empty `key_ops: []` in `Jwk::operations` (matching `js/auth`).

Public API: none. Wire: none. Add unit tests covering each fix.

## Related

- [Pre-0.22 public API audit fixes](/quest/m2/api-audit/README.md) - breaking API counterpart in m2
