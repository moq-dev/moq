# Final pre-0.22 public API cuts, consolidations, and semver fences

## Goal

Remove remaining high-leverage API footguns, accidental third-party leaks, dead or duplicate surfaces, and semver traps across Rust, JS/TS, `moq-ffi`, and `libmoq` before `0.22.0` freezes, without introducing wire changes or reopening previously settled decisions.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the final pre-`0.22.0` API audit):

- **Goal:** ✅ Full pre-`0.22.0` API cut in `m2` plus folding newly found non-breaking bugs into `m3` (rejected: narrow `m2` traps/leaks/fences only; breaking `m2` only without filing non-breaking bugs; Drop).
- **Previously settled decisions preserved (not reopened):** `MoqDelay.max` / `MoqTrackInfo.max_age` `Option<Duration>` + `moq_subscription_defaults()` (zero-default moves to [ffi-exporter](/quest/m3/ffi-exporter.md), enum rejected 2026-11-28), `MoqError` variant set (kept 2026-11-16), `@moq/watch` keeping `toHang` and re-exporting `Msf` ([watch-reexport-msf](/quest/m3/watch-reexport-msf.md), decided 2026-12-01), `@moq/obs` staying published ([cut](/quest/m3/release/cut.md)), and `moq-audio::bus` staying for `studio`.
- **Core protocol (`moq-net`, `@moq/net`):** ✅ Land all three breaking cleanups in `m2`: collapse `moq_net::Error` duplicates and drop IETF-only variants, make `with_range`/`withRange` internal, and delete `@moq/net/zod` + `readJson`/`readString` + protocol rough edges (rejected: keeping public `with_range`/`withRange`; Error + `@moq/net/zod` only; skipping).
- **Package cuts and consolidations:** ✅ Cut `@moq/hang/util` (move to a private bundled package), mark `@moq/video` and `@moq/stats` private, and fold `@moq/loc` + `rs/moq-loc` into `@moq/hang` and `moq-mux` (rejected: keeping standalone `moq-loc`; cutting `@moq/hang/util` only; keeping all packages as-is).
- **JS/TS API traps and alignments:** ✅ Land both core library fixes (`@moq/signals`, `@moq/qmux`, `@moq/auth`, `@moq/clock`, `@moq/json`) and browser/app alignments (`<moq-watch>`, `<moq-publish>`, `@moq/publish`, `@moq/room`) in `m2` (rejected: deferring browser/app alignments to `m3`; `@moq/signals` only; deferring all to `m3`).
- **Rust transport, auth, relay, and semver fences:** ✅ Land third-party leak removal (`qmux`, `moq-auth`), `#[non_exhaustive]` and fixed-array fences across crates, `moq-relay` unified `"none"`-means-unbounded config parsing, `moq-tokio` `connect::Config` split and trims, and `moq-uring` fixes while keeping `moq-uring` on `0.22.0` (rejected: deferring `moq-tokio` split; leaks/fences only; exempting `moq-uring` in `version.json`; deferring all to `m3`).
- **Rust media formats and data crates:** ✅ Land all `hang`/`moq-msf`, `moq-mux`, and `moq-json`/`moq-stats` breaking cleanups in `m2` (rejected: deferring `moq-mux` internal hiding and naming polish to `m3`; deferring all to `m3`).
- **Rust native media and gateways:** ✅ Land `moq-transcode::Config` device consolidation, `moq_audio::aec::Processor::stream_delay()` `Option<Duration>`, third-party leaks, dead exports, `moq-gst` GType rename, and `moq-audio`/`moq-video` `Capture` alignment in `m2`, while deferring gateway `Import`/`Export` unification to [gateway-import-export-align](/quest/m3/gateway-import-export-align.md) in `m3` to avoid colliding with [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) (rejected: including gateway unification in `m2`; deferring `Capture` alignment to `m3`; deferring all to `m3`).
- **`libmoq` and `moq-ffi`/wrappers:** ✅ Fix all `libmoq` final-`0.22.0` ABI bugs and all `moq-ffi`/wrapper cleanups in `m2`, aligning (not cutting) standalone `MoqAudioEncoder`/`MoqVideoEncoder` (rejected: cutting standalone encoders; deferring `close()`/wrapper parity to `m3`; `libmoq` only in `m2`).
- **Non-breaking bugs:** ✅ Fold the 4 newly found non-breaking bugs (`moq_video::decode::Consumer::set_priority`, `moq_audio::bus::Strip::set_pan` `assert!`, Dart `Server.close()` native leak, `moq-gst` shared Tokio runtime) into [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) (rejected: filing a separate `m3` quest).

Work is split by independent package and crate boundaries so PRs can land in parallel before the `0.22.0` cut. Each breaking PR marks its title with `!` and puts its migration note in `## Impact`.
