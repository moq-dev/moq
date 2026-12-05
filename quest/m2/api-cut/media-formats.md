# [M] Clean up hang, moq-msf, moq-mux, moq-json, and moq-stats public APIs

## Goal

Fix catalog validation, naming, and trait inconsistencies in `hang` and `moq-msf`, tighten type safety and hide internal codec/consumer exports in `moq-mux`, cut the no-op `moq_json::stream::Pending` type, and fix `moq_stats::produce::Config` before `0.22.0` freezes them.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ land all `hang`/`moq-msf`, `moq-mux`, and `moq-json`/`moq-stats` breaking cleanups in `m2` (rejected: deferring `moq-mux` internal hiding and naming polish to `m3`; deferring all to `m3`). Leave `moq-msf`'s `Catalog::serialize` debug panic -> runtime error and `moq_stats::produce::Config` `Debug` derive in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) (or check them off cleanly if touched directly).

Scope:

1. **`hang` and `moq-msf` (`rs/hang`, `rs/moq-msf`):**
   - Run `check_renditions()` during `Catalog::from_str` / `Deserialize` (`rs/hang/src/catalog/root.rs:229`) so invalid catalogs cannot deserialize.
   - Resolve `delay: Some(Duration::ZERO)` (unroundtrippable sentinel) vs `jitter: Some(Duration::ZERO)` (error) in `rs/hang/src/catalog/millis.rs:26,51` onto one consistent rule.
   - Unify catalog field naming across Rust and JS (`hang` and `js/hang` in the same PR per `AGENTS.md` Cross-Package Sync): `H264::inline` vs `H265::in_band`, `AV1::bitdepth` vs `VP9::bit_depth`, and `AV1::tier` (typed enum/bool instead of raw `char`).
   - Derive/implement `Serialize`/`Deserialize` on `VideoCodec` and `AudioCodec`, fix `AudioCodec::Mp2` mapping to `AudioCodecKind::Unknown`, remove dead `hang::Error::ExpectedInt`, and fix infallible `FromStr` returning `hang::Error` where `Infallible` or a proper parse error fits.
   - Unify `moq_msf::CatalogExt` blanket impl with `hang::catalog::CatalogExt` (`rs/hang/src/catalog/ext.rs:30-32`).
2. **`moq-mux` (`rs/moq-mux`):**
   - Add `#[non_exhaustive]` on `moq_mux::container::Frame` (`rs/moq-mux/src/container/mod.rs:114`).
   - Move `Ingest::rate` (`rs/moq-mux/src/ingest.rs:33`, silently ignored by RTMP/SRT/RTSP) onto WHIP where it actually applies.
   - Prevent `container::Producer<C, ()>` (`rs/moq-mux/src/container/producer.rs:417`) from exposing `set`/`set_bitrate`/`modify`/`timestamp` methods that always fail with `Error::NotPublished` (gate those methods on a published catalog type state).
   - Narrow `import::TrackStream::video` (`rs/moq-mux/src/import/track.rs:707`) so the 4 invalid `VideoFormat` variants are unrepresentable at compile time (or rejected by a video-only enum).
   - Remove the leaked `container::ts::Catalog` bound from `import::Demuxer<E>` (`rs/moq-mux/src/import/container.rs:75`).
   - Replace `catalog::Producer::next_timestamp()` + `modify(ts)` (`rs/moq-mux/src/catalog/producer.rs:736`, TOCTOU race) by having `modify` accept `Option<Timestamp>` (or compute the next timestamp under its lock).
   - Hide internal `catalog::hang::Consumer` and internal `codec::*` splitters/importers, merge `json::Options` into `json::Config`, and clean up format-specific variants on root `moq_mux::Error`.
3. **`moq-json` and `moq-stats` (`rs/moq-json`, `rs/moq-stats`):**
   - Delete no-op `moq_json::stream::Pending` (matching `@moq/json`'s `Finished` removal) and align `window::Producer::push` oversized-header error (`FrameTooLarge`).
   - In `moq_stats::produce::Config`, keep `prefix` as a validated `moq_net::Prefix` (never raw `Path`, which permits `*` that `Prefix` and origin publishing reject) and enforce non-empty/valid prefix validation at construction, make `origin` required instead of `Option` (so omitting it cannot silently disable stats), and replace `const fn totals_track()` with `const TOTALS_TRACK: &str`.

Public API: breaking in `hang` (and `js/hang` where catalog JSON/TS fields mirror Rust), `moq-msf`, `moq-mux`, `moq-json`, and `moq-stats` (list every migration in `## Impact`). Wire: none (verify catalog wire/JSON compatibility and update `doc/` + draft if any JSON key name changes).

## Related

- [Non-breaking Rust and FFI fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) - owns `moq-msf` `Catalog::serialize` runtime error and `moq-stats` `Debug` derive
