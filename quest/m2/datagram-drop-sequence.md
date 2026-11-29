# [M] Drop sequence numbers from datagram tracks and key datagrams by timestamp

## Goal

Every `moq-lite-07` datagram carries a single key, `Timestamp` (media ticks when `Timescale > 0`, or a bare integer key when `Timescale == 0`), matching `Group Start` and `moq-transport`'s `OBJECT_DATAGRAM.Group ID`:

- `moq-lite-07` `Track Datagram` removes `Sequence` (`Type = 0x0 | Subscribe ID | Timestamp | Payload`).
- `Datagram` drops its `sequence` field and `datagram::Producer` collapses `append` + `insert` into a single `write` mirroring `write_frame` across Rust (`moq-net`, `moq-e2ee`), JS (`@moq/net`, `@moq/e2ee`), `moq-ffi`, `libmoq`, and all language bindings.
- `moq-transport` egress (`rs/moq-net/src/ietf/publisher.rs` and `js/net/src/ietf/publisher.ts`) writes `OBJECT_DATAGRAM.group_id` in the subscription's advertised timescale (matching `draft-lcurley-moq-timestamp.md` on timed tracks and carrying the bare key on untimed tracks).
- `moq-lite-05/06` datagram bridges preserve rescaling into the advertised `TRACK_INFO` timescale and keep legacy `sequence` numbering consistent with `SUBSCRIBE_END`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit):

- ✅ Drop `Sequence` from `moq-lite-07` `Track Datagram` so datagrams carry one key (`Timestamp`), matching `Group Start` and `moq-transport` `OBJECT_DATAGRAM.Group ID` (rejected: keeping `Sequence` + `Timestamp` on `lite-07`; omitting `Timestamp` only when `Timescale == 0`).
- ✅ Keep separate `(Kind, Track Name)` namespaces for stream and datagram tracks on `moq-lite-07` (rejected: forbidding same-name collisions, since `moq-transport` permits mixed streams and datagrams on one track name and separate namespaces let relays bridge that without loss).
- ✅ Keep `TRACK_INFO.Refresh` and `Refresh Interval` on `moq-lite-07` (rejected: replacing them with a boolean `Dynamic` flag, which would move refresh filtering from edge relays to the origin and reduce lite functionality).
- ✅ Collapse `datagram::Producer`'s `append` and `insert` into a single `write` mirroring `write_frame` (rejected: keeping `append` returning `Result<()>`).

### Target public API

- **Rust (`moq-net`):**
  - `datagram::Datagram { timestamp: Timestamp, payload: Bytes }` (no `sequence`).
  - `datagram::Producer::write(&mut self, timestamp: Timestamp, payload: impl IntoBytes) -> Result<()>` (replaces `append` and `insert`; continues allowing arbitrary/unordered/repeated timestamps as datagrams are unreliable, while checking timescale match and `< 2^61` bounds).
- **JS (`@moq/net`):**
  - `Datagram { timestamp: Timestamp, payload: Uint8Array }` (no `sequence`).
  - `Datagram.Producer.write(datagram: Datagram): void` (replaces `append` and `insert`, mirroring `TrackProducer.writeFrame`).
- **E2EE (`rs/moq-e2ee`, `js/e2ee`, and `drafts/draft-lcurley-moq-e2ee.md` / `moq-e2ee-01-wip`):**
  - Update both Rust and JS E2EE datagram writers and readers (and the `moq-e2ee-01-wip` draft/vectors) to derive datagram AEAD nonces and duplicate-window keys from `(timestamp.value(), 0)` instead of `sequence`, refusing duplicate keys (`Error::Reuse`) before encryption just like groups.
  - Drop `sequence` from E2EE `Datagram` and `Event` types, collapse E2EE `datagram::Producer` to `write(timestamp, plaintext)`, and update `MAX_DATAGRAM_HEADER` plus the stale `append`/`insert` and `Sequence` notes in [net-wrap README](/quest/m5/net-wrap/README.md) and [net-wrap e2ee](/quest/m5/net-wrap/e2ee.md).
- **`moq-ffi` (Swift, Kotlin, Go, Python, Dart, C++) and `libmoq` (C ABI):**
  - `MoqDatagram { timestamp: MoqTimestamp, payload: Vec<u8> }` (no `sequence`).
  - `MoqDatagramProducer::write(datagram: MoqDatagram) -> Result<()>` (replaces `append` and `insert`).
  - `moq_publish_datagrams_write(datagrams, payload, payload_size, timestamp) -> i32` (replaces `moq_publish_datagrams_append` and `moq_publish_datagrams_insert`) and drop `sequence` from the C `MoqDatagram` struct.

### Wire and bridge rules

- **`moq-lite-07`:** Remove `Sequence (i)` from `Track Datagram` in `rs/moq-net/src/lite/datagram.rs`, `js/net/src/lite/datagram.ts`, `drafts/draft-lcurley-moq-lite.md`, and `doc/concept/moq-lite.md`.
- **`moq-lite-05/06` bridge:**
  - Preserve existing `Stamp::wire` rescaling so bridged datagrams encode `timestamp` in the subscription's advertised `TRACK_INFO` timescale (even when a same-name stream and datagram track use different timescales; drop datagrams that cannot rescale into the advertised timescale).
  - Keep the legacy wire `sequence` separate from the media `timestamp` (using a monotonic legacy sequence per subscription on egress) and derive `SUBSCRIBE_END.group` from the high-water mark across both stream groups and legacy datagrams so released `lite-06` clients never reject a clean `SUBSCRIBE_END` as a protocol violation. On ingress, discard the legacy `sequence` and read `timestamp`.
- **`moq-transport` bridge (`rs/moq-net/src/ietf/publisher.rs` and `js/net/src/ietf/publisher.ts`):**
  - Rescale each datagram's `timestamp` into the subscription's advertised `ID_TIMESCALE` (the datagram track's own timescale on a datagram-only subscription, or the stream track's advertised timescale on a mixed same-name subscription) and write that value to `OBJECT_DATAGRAM.group_id` (fixing the timed datagram contradiction with `draft-lcurley-moq-timestamp.md`, where `group_id` previously sent `sequence`). On an untimed subscription (`ID_TIMESCALE` absent), emit the bare unscaled key; on a mixed same-name subscription where one half is timed and the other is untimed (or a datagram timestamp cannot be rescaled without corrupting its key), drop the unconvertible datagrams rather than emitting wrong-unit `Group ID`s.
  - On ingress, continue decoding `timestamp` from `OBJECT_DATAGRAM.group_id` under the subscription's timing.
- Update `just check` and `just test interop --all`, including interop tests for timed datagrams across `moq-lite-07` and `moq-transport` draft-23, mixed-timescale same-name bridging, and `lite-06` `SUBSCRIBE_END` after bridged datagrams.

Public API (breaking): `Datagram` drops `sequence`, and `datagram::Producer` replaces `append`/`insert` with `write` across Rust, JS, `moq-e2ee`, `js/e2ee`, `moq-ffi`, `libmoq`, and language bindings. Wire (breaking on `moq-lite-07-wip` and `moq-e2ee-01-wip`): `Track Datagram` drops `Sequence (i)` and E2EE datagram nonces key off `timestamp`.

## Related

- [Serve relayed lite-07 datagram tracks to moq-transport subscribers](/quest/m3/ietf-relayed-datagrams.md) - fixes relayed lite-07 datagram tracks not being resolved for `moq-transport` subscribers
