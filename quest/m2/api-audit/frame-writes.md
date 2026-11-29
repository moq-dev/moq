# [M] Take Frame in moq-net group and frame writes and rename Frame::arrived to created

## Goal

Every `moq-net` group and frame write method takes `moq_net::frame::Frame` (matching JS `@moq/net` and `moq-ffi`, as well as `datagram::Producer`), and `Frame` renames its timestamp-of-creation field and accessor from `arrived` to `created`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848)):

- ✅ Take `Frame` on `append_group`, `create_group`, `claim_group`, and `write_frame` across `moq-net`, and rename `Frame`'s private `arrived` field and `Frame::arrived()` method to `created` / `Frame::created()` (rejected: keeping `(timestamp, data)` in Rust; keeping `Frame::arrived()`).

Caused by: [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) kept two-argument `(timestamp, data)` on Rust's new `append_group`/`create_group`/`claim_group` while JS and `moq-ffi` took `Frame`.

Changes:

1. **`rs/moq-net/src/model/frame.rs`:**
   - Rename `Frame`'s private `arrived: Instant` field to `created: Instant` and `Frame::arrived(&self) -> Instant` to `Frame::created(&self) -> Instant` (updating doc comments to describe when the frame was created/landed in cache).
   - Keep `Frame::new(timestamp: Timestamp, payload: impl IntoBytes) -> Self` ergonomic so callers write `track.append_group(Frame::new(ts, data))` or pass an existing `Frame`.
2. **`rs/moq-net/src/model/track.rs` and `rs/moq-net/src/model/group.rs`:**
   - Change `track::Producer::{append_group, create_group, claim_group, write_frame}`, `track::FillGroups::create_group` (and any other `create_group` helper), and `group::Producer::write_frame` from `(timestamp: Timestamp, data: B)` to `(frame: Frame)` (or `impl Into<Frame>` only if needed; plain `Frame` keeps types unambiguous).
   - Leave `append_frame(frame::Info)` / `create_frame(frame::Info)` unchanged for streaming large frames chunk by chunk.
3. **Update all workspace callers and docs (`rs/moq-mux`, `rs/moq-json`, `rs/moq-archive`, `rs/moq-stats`, `rs/moq-ffi`, `rs/libmoq`, `rs/moq-net-tests`, `rs/moq-relay`, `rs/moq-cli`, `doc/`):**
   - Update `frame.arrived()` call sites (e.g. `rs/moq-mux/src/container/consumer.rs:1652`) to `frame.created()`.
   - Update every `append_group`/`create_group`/`claim_group`/`write_frame` call site to pass `Frame::new(ts, data)` (or pass an already-constructed `Frame` directly).

Public API: breaking in `moq-net`. Wire: none.
