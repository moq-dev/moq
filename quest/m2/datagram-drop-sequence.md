# [M] Drop sequence numbers from datagram tracks and key datagrams by timestamp

## Goal

Every `moq-lite-07` datagram carries a single key, `Timestamp` (media ticks when `Timescale > 0`, or a bare integer key when `Timescale == 0`), matching `Group Start` and `moq-transport`'s `OBJECT_DATAGRAM.Group ID`:

- `moq-lite-07` `Track Datagram` removes `Sequence` (`Type = 0x0 | Subscribe ID | Timestamp | Payload`).
- `Datagram` drops its `sequence` field and `datagram::Producer` collapses `append` + `insert` into a single `write` mirroring `write_frame` across Rust (`moq-net`, `moq-e2ee`), JS (`@moq/net`), `moq-ffi`, `libmoq`, and all language bindings.
- `moq-transport` egress (`rs/moq-net/src/ietf/publisher.rs` and `js/net/src/ietf/publisher.ts`) writes `OBJECT_DATAGRAM.group_id = datagram.timestamp.value()` (matching `draft-lcurley-moq-timestamp.md` on timed tracks and carrying the bare key on untimed tracks).
- `moq-lite-05/06` datagram bridges write `timestamp.value()` for both legacy wire fields on egress and read `timestamp` on ingress.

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
- **`moq-e2ee`:**
  - `datagram::Datagram { timestamp: moq_net::Timestamp, plaintext: Bytes }` (no `sequence`).
  - `datagram::Producer::write(&mut self, timestamp: moq_net::Timestamp, plaintext: &[u8]) -> Result<()>` sealing under `(timestamp.value(), 0)` via `claim.allocate(Some(timestamp.value()), ...)`, continuing to refuse duplicate keys (`Error::Reuse`) before AEAD encryption, just like groups. Update `Event` fields from `sequence` to `timestamp` (or `key`) and update `MAX_DATAGRAM_HEADER` / [net-wrap e2ee](/quest/m5/net-wrap/e2ee.md) notes if affected.
- **`moq-ffi` (Swift, Kotlin, Go, Python, Dart, C++) and `libmoq` (C ABI):**
  - `MoqDatagram { timestamp: MoqTimestamp, payload: Vec<u8> }` (no `sequence`).
  - `MoqDatagramProducer::write(datagram: MoqDatagram) -> Result<()>` (replaces `append` and `insert`).
  - `moq_publish_datagrams_write(datagrams, payload, payload_size, timestamp) -> i32` (replaces `moq_publish_datagrams_append` and `moq_publish_datagrams_insert`) and drop `sequence` from the C `MoqDatagram` struct.

### Wire and interop updates

- **`moq-lite-07`:** Remove `Sequence (i)` from `Track Datagram` in `rs/moq-net/src/lite/datagram.rs`, `js/net/src/lite/datagram.ts`, `drafts/draft-lcurley-moq-lite.md`, and `doc/concept/moq-lite.md`. On `lite-05/06`, emit `sequence = timestamp.value()` and `timestamp = timestamp.value()`, and decode `timestamp`.
- **`moq-transport`:** Emit `OBJECT_DATAGRAM.group_id = datagram.timestamp.value()` in `rs/moq-net/src/ietf/publisher.rs` (fixing the timed datagram contradiction with `draft-lcurley-moq-timestamp.md`, where `group_id` previously sent `sequence`) and `js/net/src/ietf/publisher.ts`; decode `timestamp` from `group_id` as today.
- Update `just check` and `just test interop --all`, including a timed datagram interop test across `moq-lite-07` and `moq-transport` draft-23 verifying `timestamp` round-trips intact.

Public API (breaking): `Datagram` drops `sequence`, and `datagram::Producer` replaces `append`/`insert` with `write` across Rust, JS, `moq-e2ee`, `moq-ffi`, `libmoq`, and language bindings. Wire (breaking on `moq-lite-07-wip`): `Track Datagram` drops `Sequence (i)`.

## Related

- [Serve relayed lite-07 datagram tracks to moq-transport subscribers](/quest/m3/ietf-relayed-datagrams.md) - fixes relayed lite-07 datagram-only tracks returning `DOES_NOT_EXIST` to `moq-transport` subscribers
