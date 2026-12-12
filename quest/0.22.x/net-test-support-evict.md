# [S] Expose track::Producer::evict behind moq-net's test-support feature

## Goal

Expose `track::Producer::evict(&self, key: u64)` behind `moq-net`'s existing `test-support` feature so downstream and workspace tests can evict open or finished cached groups through the real pool-eviction path without enabling `fuzz` or overflowing the 32 MiB group cache, and migrate internal tests off `moq_net::fuzz::evict`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11419](https://github.com/moq-dev/moq/issues/11419)): ✅ expose `track::Producer::evict(&self, key: u64)` under `moq-net`'s existing `test-support` feature and migrate internal tests off `moq_net::fuzz::evict` (rejected: adding `group::Producer::evict(self)` and `group::Finished::evict(self)`; introducing a new `test-util` feature; keeping eviction behind `fuzz`).

Implementation:
1. **Expose `track::Producer::evict`:** In `rs/moq-net/src/model/track/producer.rs`, promote the existing `#[cfg(all(test, feature = "async"))] pub(crate) fn evict(&self, key: u64)` to `#[cfg(any(test, feature = "test-support"))] pub fn evict(&self, key: u64)` with `/// Behind the \`test-support\` feature: a test's door, not an API.`
   - Make it work cleanly regardless of whether `async` is enabled, and make it a no-op when the track is already closed or `key` is not currently cached (`TrackState::let_go` currently panics via `.expect("a cached group")` if `uncache(key)` returns `None`; guard before calling `evict_group` or make `evict_group` tolerate an absent key).
   - Update the `test-support` feature comment in `rs/moq-net/Cargo.toml`.
   - Keep this Rust-only (matching `moq-net`'s other `test-support` doors, which have no JS `@moq/net` counterparts).
2. **Migrate internal callers:** Replace `moq_net::fuzz::evict(...)` calls in `rs/moq-hls/src/export/mod.rs` and `rs/moq-mux/src/container/consumer.rs` with `track.evict(key)`, and switch their `[dev-dependencies]` on `moq-net` from `features = ["fuzz"]` to `features = ["test-support"]` if nothing else in those crates uses `moq_net::fuzz` (keeping `rs/moq-net/benches/backing.rs` working; migrate it too and remove `moq_net::fuzz::evict` if no callers remain).
3. **Tests:** Add tests in `rs/moq-net` covering both open and finished groups evicted via `track::Producer::evict(key)`:
   - Readers short of the group's end observe `Error::Stream(StreamError::Evicted)`.
   - When the track has a `track::Requests` handler, subsequent reads ride a fill flight, matching real pool eviction.
   - Evicting an absent or already-evicted key is a safe no-op.
4. Run `quest gate just ci origin/main` (including `just rs check` with and without `test-support`/`async` and `just api-diff`).

## Closes

- [#11419](https://github.com/moq-dev/moq/issues/11419)
