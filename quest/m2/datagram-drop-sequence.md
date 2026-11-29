# [M] Drop sequence numbers from datagram tracks and key datagrams by timestamp

## Goal

Every `moq-lite-07` datagram carries a single key, `Timestamp` (media ticks when `Timescale > 0`, or a bare integer key when `Timescale == 0`), matching `Group Start` and `moq-transport`'s `OBJECT_DATAGRAM.Group ID`:

- `moq-lite-07` `Track Datagram` removes `Sequence` (`Type = 0x0 | Subscribe ID | Timestamp | Payload`).
- `Datagram` drops its `sequence` field and `datagram::Producer` collapses `append` + `insert` into a single `write` mirroring `write_frame` across Rust (`moq-net`, `moq-e2ee`), JS (`@moq/net`, `@moq/e2ee`), `moq-ffi`, `libmoq`, and all language bindings.
- Delete the `moq-lite-05/06` datagram-track bridge (`Legacy`, `HeldDatagrams`, `LegacyDatagrams`, and JS equivalents): datagram tracks are `moq-lite-07+` and `moq-transport` only (no released `lite-05/06` client implements independent datagram tracks; `lite-05/06` stream tracks stay untouched).
- `moq-transport` datagram egress (`rs/moq-net/src/ietf/publisher.rs` and `js/net/src/ietf/publisher.ts`) serves datagram-only tracks only (no mixed same-name stream+datagram forwarding over `moq-transport`), advertising the datagram track's own `ID_TIMESCALE` on `SUBSCRIBE_OK` and writing `OBJECT_DATAGRAM.group_id = datagram.timestamp.value()` with `object_id = 0` (matching `draft-lcurley-moq-timestamp.md` with zero timescale conversion or stream `(Group ID, 0)` collisions).
- `moq-e2ee` (`rs/moq-e2ee`, `js/e2ee`, and `moq-e2ee-01-wip`) derives datagram AEAD nonces from `(timestamp.value(), 0)`, matching groups directly.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit, updated after PR [moq-dev/moq#9911](https://github.com/moq-dev/moq/pull/9911) round-3 review):

- ✅ Drop `Sequence` from `moq-lite-07` `Track Datagram` so datagrams carry one key (`Timestamp`), matching `Group Start` and `moq-transport` `OBJECT_DATAGRAM.Group ID` (rejected: keeping `Sequence` + `Timestamp` on `lite-07`; omitting `Timestamp` only when `Timescale == 0`).
- ✅ Delete the `moq-lite-05/06` datagram-track bridge (superseding the 2026-11-16 `lite07-finalize.md` note keeping it, matching [moq-dev/moq#9902](https://github.com/moq-dev/moq/pull/9902)): independent datagram tracks do not exist on `release`, and keeping the legacy bridge forced lossy timescale conversions, legacy sequence identity conflicts, and `SUBSCRIBE_END` bookkeeping (rejected: keeping the `lite-05/06` datagram bridge).
- ✅ Limit `moq-transport` datagram egress to datagram-only tracks (no mixed same-name stream+datagram forwarding over `moq-transport`), while keeping separate `(Kind, Track Name)` namespaces on `moq-lite-07` (rejected: forbidding same-name collisions on `moq-lite-07`; trying to serve mixed same-name stream+datagram tracks over `moq-transport`, where both share `(Group ID, Object ID = 0)` and one `ID_TIMESCALE`).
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
  - Seal and open datagrams with 96-bit nonce `u64(timestamp.value()) || u32(0)` (rejecting `timestamp.value() > 2^53 - 1` as `Error::Identity` and duplicate keys as `Error::Reuse` before encryption, matching groups directly; since `lite-05/06` bridging and mixed-timescale `moq-transport` forwarding are removed, datagram timescales never change across hops).
  - Key `DatagramWindow` duplicate suppression by `timestamp.value()`, drop `sequence` from E2EE `Datagram` and `Event` types, collapse E2EE `datagram::Producer` to `write(timestamp, plaintext)`, update both Rust and JS E2EE implementations and `moq-e2ee-01-wip` vectors/draft, and update `MAX_DATAGRAM_HEADER` plus the stale `append`/`insert` and `Sequence` notes in [net-wrap README](/quest/m5/net-wrap/README.md) and [net-wrap e2ee](/quest/m5/net-wrap/e2ee.md).
- **`moq-ffi` (Swift, Kotlin, Go, Python, Dart, C++) and `libmoq` (C ABI):**
  - `MoqDatagram { timestamp: MoqTimestamp, payload: Vec<u8> }` (no `sequence`).
  - `MoqDatagramProducer::write(datagram: MoqDatagram) -> Result<()>` (replaces `append` and `insert`).
  - `moq_publish_datagrams_write(datagrams, payload, payload_size, timestamp) -> i32` (replaces `moq_publish_datagrams_append` and `moq_publish_datagrams_insert`) and drop `sequence` from the C `MoqDatagram` struct.

### Wire and transport updates

- **`moq-lite-07`:** Remove `Sequence (i)` from `Track Datagram` in `rs/moq-net/src/lite/datagram.rs`, `js/net/src/lite/datagram.ts`, `drafts/draft-lcurley-moq-lite.md`, and `doc/concept/moq-lite.md`.
- **`moq-lite-05/06`:** Delete the datagram-track bridge (`Legacy`, `HeldDatagrams`, `LegacyDatagrams` in `rs/moq-net/src/lite/publisher.rs`, plus `lite-05/06` datagram-track receive/bridge branches in `rs/moq-net/src/lite/subscriber.rs` and `js/net/src/lite/{publisher,subscriber}.ts`). A `broadcast.datagrams(name)` lookup over a `lite-05/06` session fails with `Error::Unsupported` (or `NotSupported`), and `lite-05/06` `SUBSCRIBE` serves stream tracks only. Update `doc/concept/moq-lite.md` and `rs/moq-net/src/model/datagram.rs` docs accordingly.
- **`moq-transport` (`rs/moq-net/src/ietf/{publisher,subscriber}.rs` and `js/net/src/ietf/{publisher,subscriber}.ts`):**
  - Serve datagrams only for datagram-only tracks (when a stream track exists at that name, `SUBSCRIBE` serves the stream track alone and does not emit `OBJECT_DATAGRAM`s beside it, eliminating `(Group ID, 0)` collisions and timescale mismatches).
  - For datagram-only tracks, advertise the datagram track's own `ID_TIMESCALE` on `SUBSCRIBE_OK` (omitted when untimed), emit `OBJECT_DATAGRAM` with `group_id = datagram.timestamp.value()` and `object_id = 0` (fixing the contradiction with `draft-lcurley-moq-timestamp.md`), and decode `timestamp` from `group_id` on ingress. Update `doc/concept/standard.md` to match.
- Run `just check` and `just test interop --all`, including tests for timed and untimed datagram-only tracks across `moq-lite-07` and `moq-transport` draft-23, E2EE datagrams in Rust and JS, and confirming `lite-05/06` refuses datagram tracks cleanly while stream tracks keep working.

Public API (breaking): `Datagram` drops `sequence`, and `datagram::Producer` replaces `append`/`insert` with `write` across Rust, JS, `moq-e2ee`, `js/e2ee`, `moq-ffi`, `libmoq`, and language bindings; `lite-05/06` no longer bridges datagram tracks and `moq-transport` serves datagrams only for datagram-only tracks. Wire (breaking on `moq-lite-07-wip` and `moq-e2ee-01-wip`): `Track Datagram` drops `Sequence (i)` and E2EE datagram nonces key off `timestamp.value()`.

## Related

- [Serve relayed lite-07 datagram tracks to moq-transport subscribers](/quest/m3/ietf-relayed-datagrams.md) - fixes relayed lite-07 datagram-only tracks returning `DOES_NOT_EXIST` to `moq-transport` subscribers
