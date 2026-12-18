# [XS] Expose moq_hls::export::Config::fallback_interval as a plain pub field

## Goal

Before the `0.22.x` patch release, `moq_hls::export::Config::fallback_interval` matches the rest of `Config` (`window`, `catalog_format`) as a plain `pub` field validated when used, instead of a private field with redundant `fallback_interval()` / `set_fallback_interval()` accessors.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ make the unpublished `moq_hls::export::Config::fallback_interval` a plain `pub` field matching `window` and `catalog_format` and remove `fallback_interval()` / `set_fallback_interval()` (rejected: keeping getter/setter accessors on an otherwise plain-field config struct).

Steps:
- In `rs/moq-hls/src/export/mod.rs`, make `Config::fallback_interval: Option<Duration>` `pub` (default `None`), remove `Config::fallback_interval()` and `Config::set_fallback_interval()`, and validate `Some(Duration::ZERO)` where `Config` is consumed (keeping `Error::InvalidFallbackInterval` or validating at export/server construction).
- Update callers, doc comments, and tests across `rs/moq-hls/` (`lib.rs`, `error.rs`, `export/`, `server/`, `tests/integration/server.rs`).
- Verify `just api-diff --deny --changed=origin/release rust` passes cleanly (`fallback_interval` is unpublished).

Public API: replaces unpublished `moq_hls::export::Config::{fallback_interval, set_fallback_interval}` methods with a `pub fallback_interval: Option<Duration>` field. Wire: none.
