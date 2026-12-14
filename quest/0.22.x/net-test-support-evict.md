# [S] Expose track::Producer::evict behind moq-net's test-support feature

## Goal

Expose `track::Producer::evict(&self, key: u64)` behind `moq-net`'s existing `test-support` feature so downstream and workspace tests can evict open or finished cached groups through the real pool-eviction path without enabling `fuzz` or overflowing the 32 MiB group cache, and migrate internal tests off `moq_net::fuzz::evict`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11419](https://github.com/moq-dev/moq/issues/11419)): ✅ expose `track::Producer::evict(&self, key: u64)` under `moq-net`'s existing `test-support` feature and migrate internal tests off `moq_net::fuzz::evict` (rejected: adding `group::Producer::evict(self)` and `group::Finished::evict(self)`; introducing a new `test-util` feature; keeping eviction behind `fuzz`).

Implementation:
1. **Expose `track::Producer::evict` via the pool-eviction path:** In `rs/moq-net/src/model/track/producer.rs`, add `#[cfg(any(test, feature = "test-support"))] pub fn evict(&self, key: u64)` with `/// Behind the \`test-support\` feature: a test's door, not an API.` backed by `TrackState::evict_for_debt` (`rs/moq-net/src/model/track/state.rs:483-500`), NOT the expiry-only `evict_group` helper (which leaves the group stale instead of calling `lose()` so readers can re-request it via `track::Requests`). Keep the existing `#[cfg(all(test, feature = "async"))]` expiry helper separate (e.g. `evict_expired_group`) if internal unit tests rely on expiry-without-`lose` behavior.
   - Make `evict` work regardless of whether `async` is enabled, and make it a safe no-op when the track is closed or `key` is not currently cached (`evict_for_debt` currently calls `.expect("a cached group")` on `lookup.get(&key)`; guard on lookup presence so absent or already-evicted keys do not panic).
   - Update the `test-support` feature comment in `rs/moq-net/Cargo.toml`.
   - Keep this Rust-only (matching `moq-net`'s other `test-support` doors, which have no JS `@moq/net` counterparts).
2. **Migrate internal callers carefully:** Replace `moq_net::fuzz::evict(...)` calls in `rs/moq-hls/src/export/mod.rs` and `rs/moq-mux/src/container/consumer.rs` with `track.evict(key)`, and switch their `[dev-dependencies]` on `moq-net` from `features = ["fuzz"]` to `features = ["test-support"]` if nothing else in those crates uses `moq_net::fuzz` (keeping `rs/moq-net/benches/backing.rs` working; migrate it too and remove `moq_net::fuzz::evict` if no callers remain).
   - Verify each migrated test still exercises its exact scenario, since `fuzz::evict` only aborted the group handle while `track.evict` also uncaches, calls `lose()`, and skips multi-group runs (`rs/moq-hls/src/export/mod.rs:4572,4603,4767,4798` pair eviction with `requests.drop_groups`, and `rs/moq-mux/src/container/consumer.rs:5986-5993` finishes the track before evicting, requiring a `track::Producer` clone retained before `finish()` or `track::Finished::evict` if needed).
3. **Tests:** Add tests in `rs/moq-net` covering both open and finished groups evicted via `track::Producer::evict(key)`:
   - Readers short of the group's end observe `Error::Stream(StreamError::Evicted)`.
   - When the track has a `track::Requests` handler, subsequent reads ride a fill flight, matching real pool eviction.
   - Evicting an absent or already-evicted key is a safe no-op.
4. Run `quest gate just ci origin/main` (including `just rs check` with and without `test-support`/`async` and `just api-diff`).

## Closes

- [#11419](https://github.com/moq-dev/moq/issues/11419)
