# [M] Take Frame in moq-net writes and rename arrived() to created()

## Goal

Every `moq-net` group, frame, and datagram write method takes a single value (`moq_net::frame::Frame` or `moq_net::datagram::Datagram`), matching JS `@moq/net` and `moq-ffi`, and `Frame` / `group::Consumer` use `created()` instead of `arrived()`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848)):

- ✅ Take `Frame` on `append_group`, `create_group`, `claim_group`, and `write_frame` across `moq-net`, and rename `Frame`'s private `arrived` field and `Frame::arrived()` method to `created` / `Frame::created()` (rejected: keeping `(timestamp, data)` in Rust; keeping `Frame::arrived()`).
- Round 1 review fixes: also update `datagram::Producer::append` (coordinated with [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md) collapsing `append`/`insert` into `write(datagram: Datagram)`), rename `group::Consumer::arrived()` to `created()` beside `Frame::created()` so docs and `moq-mux` stay consistent, and name `track::Finished::create_group` explicitly.

Caused by: [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) kept two-argument `(timestamp, data)` on Rust's new `append_group`/`create_group`/`claim_group` while JS and `moq-ffi` took `Frame`.

Changes:

1. **`rs/moq-net/src/model/frame.rs` and `rs/moq-net/src/model/group.rs`:**
   - Rename `Frame`'s private `arrived: Instant` field to `created: Instant` and `Frame::arrived(&self) -> Instant` to `Frame::created(&self) -> Instant`.
   - Rename `group::Consumer::arrived(&self) -> Instant` (and internal `Cached.arrived` field) to `created()` / `created`, updating its doc link to `frame::Frame::created`.
   - Keep `Frame::new(timestamp: Timestamp, payload: impl IntoBytes) -> Self` ergonomic so callers write `track.append_group(Frame::new(ts, data))` or pass an existing `Frame`.
2. **`rs/moq-net/src/model/track.rs`, `rs/moq-net/src/model/group.rs`, and `rs/moq-net/src/model/datagram.rs`:**
   - Change `track::Producer::{append_group, create_group, claim_group, write_frame}`, `track::Finished::create_group`, and `group::Producer::write_frame` from `(timestamp: Timestamp, data: B)` to `(frame: Frame)`.
   - Change `datagram::Producer::append` (or `datagram::Producer::write` if [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md) lands first) from `(timestamp: Timestamp, payload: B)` to take a single `Datagram` (or `Frame`-like single value matching `Datagram::new(timestamp, payload)` once `sequence` is dropped), so `moq-net` does not ship mixed 1-arg frame writes beside 2-arg datagram writes.
   - Leave `append_frame(frame::Info)` / `create_frame(frame::Info)` unchanged for streaming large frames chunk by chunk.
3. **Update all workspace callers and docs (`rs/moq-mux`, `rs/moq-json`, `rs/moq-archive`, `rs/moq-stats`, `rs/moq-ffi`, `rs/libmoq`, `rs/moq-net-tests`, `rs/moq-relay`, `rs/moq-cli`, `doc/`):**
   - Update `frame.arrived()` and `group.arrived()` call sites (e.g. `rs/moq-mux/src/container/consumer.rs:1334,1652`) to `.created()`.
   - Update every `append_group`/`create_group`/`claim_group`/`write_frame` (and `datagram::Producer::append`) call site to pass `Frame::new(ts, data)` / `Datagram`.

Public API: breaking in `moq-net`. Wire: none.

## Related

- [Drop sequence numbers from datagram tracks](/quest/m2/datagram-drop-sequence.md) - collapses `datagram::Producer::append`/`insert` into `write(datagram: Datagram)`
