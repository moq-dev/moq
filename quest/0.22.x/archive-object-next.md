# [S] Expose Info::object_next helper in moq-archive

## Goal

`moq_archive::Info` exposes a pure byte-decoding helper (`Info::object_next(&self, bytes: &[u8]) -> Result<moq_net::track::Position>`) that decodes a stored media object's bytes and returns its exclusive resume `Position` (covering multi-group, mid-group continuation, and end-only objects for both v2 and v3, timed and untimed) without exposing internal layout types or duplicating the entry-table walk.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11977](https://github.com/moq-dev/moq/issues/11977)):
- ✅ Pure byte-decoding helper on `moq_archive::Info` wrapping existing `layout::Object::decode` + `Object::next` (rejected: header-only metadata struct; acknowledged-progress handle on `Producer`; relying solely on [Return an opaque Summary of track end positions from moq_archive::Producer::run](/quest/0.23/archive-producer-summary.md)).

Verified state on `main`:
- `rs/moq-archive/src/info.rs:13-77` defines `pub struct Info` (carrying `priority: i8` and `timescale: Option<Timescale>`, which already determines `timed = self.timescale.is_some()`).
- `rs/moq-archive/src/layout.rs:228-242` (`pub(crate) fn next(&self) -> Result<Position>`) already computes the exact exclusive `moq_net::track::Position` after the object's last frame or declared group end, and `layout::Object::decode(buf, timed)` (`rs/moq-archive/src/layout.rs:293-365`) already decodes both v2 and v3 media objects and validates the table and payload length.
- `rs/moq-archive/src/lib.rs:128` keeps `mod layout;` private.

Implementation guidance:
- **Public helper (`rs/moq-archive/src/info.rs`)**:
  - Add `pub fn object_next(&self, bytes: &[u8]) -> Result<moq_net::track::Position>` on `moq_archive::Info`, calling `crate::layout::Object::decode(bytes, self.timescale.is_some())?.next()`.
  - Document clearly that it accepts the bytes of one stored media object (`<track>/<group>-<frame>`) matching this track's `.info` (both v2 and v3; passing an `Info` whose `timescale` presence disagrees with the object gives an unspecified result) and returns the exclusive resume `Position` (next frame within an unfinished group, or `(last_group + 1, 0)` when the last entry declares a group end), failing with `moq_archive::Error` on unsupported versions, malformed tables, or truncated payloads.
  - Keep `layout` and `layout::Object` strictly crate-internal (`mod layout;`).
- **Verification**:
  - Add unit tests in `rs/moq-archive/src/info.rs` (or `layout.rs` / `producer/tests.rs`) covering:
    - Single-group and multi-group objects (both timed and untimed tracks, v2 and v3 including inline skip runs).
    - Mid-group continuation objects (`frame_start > 0`, returning `(group, frame_start + frames.len())`).
    - End-only objects (`frames.is_empty()` with `end.is_some()`, returning `Position::group(sequence + 1)`).
    - Trailing group with declared `end` after frames (`Position::group(sequence + 1)`).
    - Invalid bytes, wrong version, and truncated payload errors.
    - Consistency with a real `Producer` PUT captured through a wrapping `ObjectStore`.
  - Run `just api-diff --deny` to confirm additive-only compatibility.

Public API: additive `Info::object_next(&self, bytes: &[u8]) -> Result<moq_net::track::Position>` on `moq_archive::Info` (Rust-only). Wire: none.

## Related

- [Return an opaque Summary of track end positions from moq_archive::Producer::run](/quest/0.23/archive-producer-summary.md) - clean-end summary on `Producer::run()` completion (complementary; does not cover mid-run crash recovery from acknowledged PUTs)

## Closes

- [#11977](https://github.com/moq-dev/moq/issues/11977)
