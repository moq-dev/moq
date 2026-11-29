# [M] Drop sequence numbers from datagram tracks and key datagrams by timestamp

## Goal

Every `moq-lite-07` datagram carries a single key, `Timestamp` (media ticks when `Timescale > 0`, or a bare integer key when `Timescale == 0`), matching `Group Start` and `moq-transport`'s `OBJECT_DATAGRAM.Group ID`:

- `moq-lite-07` `Track Datagram` removes `Sequence` (`Type = 0x0 | Subscribe ID | Timestamp | Payload`).
- `Datagram` drops its `sequence` field and `datagram::Producer` collapses `append` + `insert` into a single `write` mirroring `write_frame` across Rust (`moq-net`, `moq-e2ee`), JS (`@moq/net`, `@moq/e2ee`), `moq-ffi`, `libmoq`, and all language bindings.
- Keep the `moq-lite-05/06` legacy datagram wire behavior working for released `moq-ffi` and `libmoq` clients during rolling upgrades, limiting the removal of `Sequence` to `moq-lite-07-wip` and the public `Datagram` API.
- `moq-transport` egress (`rs/moq-net/src/ietf/publisher.rs` and `js/net/src/ietf/publisher.ts`) writes `OBJECT_DATAGRAM.group_id = datagram.timestamp.value()` with `object_id = 0` (matching `draft-lcurley-moq-timestamp.md`), suppressing mixed same-name datagrams only when the source distinguishes track kinds (local or `moq-lite-07`) so `moq-transport` relay chains keep forwarding datagram-only tracks.
- `moq-e2ee` (`rs/moq-e2ee`, `js/e2ee`, and `moq-e2ee-01-wip`) derives datagram AEAD nonces from `(timestamp.value(), 0)`, matching groups directly and excluding lossy `lite-05/06` mixed-timescale conversions from protected delivery.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit, updated after PR [moq-dev/moq#9911](https://github.com/moq-dev/moq/pull/9911) review):

- ✅ Drop `Sequence` from `moq-lite-07` `Track Datagram` so datagrams carry one key (`Timestamp`), matching `Group Start` and `moq-transport` `OBJECT_DATAGRAM.Group ID` (rejected: keeping `Sequence` + `Timestamp` on `lite-07`; omitting `Timestamp` only when `Timescale == 0`).
- ✅ Keep the `moq-lite-05/06` datagram bridge working for released `moq-ffi` and `libmoq` clients during rolling upgrades (`origin/release` ships `MoqTrackProducer.appendDatagram`, `MoqTrackConsumer.recvDatagram`, `moq_publish_track_datagram`, and `moq_consume_datagrams` over `lite-05/06`), limiting `Sequence` removal to `moq-lite-07-wip` and the public `Datagram` API (rejected: deleting the `lite-05/06` datagram bridge, which would cut off released `moq-ffi`/`libmoq` datagram clients).
- ✅ Keep separate `(Kind, Track Name)` namespaces on `moq-lite-07`, and suppress same-name mixed datagram egress on `moq-transport` only when the source distinguishes track kinds (local or `lite-07`) so `moq-transport` relay chains preserve datagram-only tracks (rejected: forbidding same-name collisions on `lite-07`; suppressing datagrams for `moq-transport` sources whose upstream `SUBSCRIBE` always creates a stream placeholder).
- ✅ Keep `TRACK_INFO.Refresh` and `Refresh Interval` on `moq-lite-07` (rejected: replacing them with a boolean `Dynamic` flag, which would move refresh filtering from edge relays to the origin and reduce lite functionality).
- ✅ Collapse `datagram::Producer`'s `append` and `insert` into a single `write` mirroring `write_frame` (rejected: keeping `append` returning `Result<()>`).

### Target public API

- **Rust (`moq-net`):**
  - `datagram::Datagram { timestamp: Timestamp, payload: Bytes }` (no `sequence`, with `Datagram::new(timestamp: Timestamp, payload: impl IntoBytes) -> Self`).
  - `datagram::Producer::write(&mut self, datagram: Datagram) -> Result<()>` (replaces `append` and `insert`, mirroring `write_frame(Frame)` from [frame-writes](/quest/m2/api-audit/frame-writes.md)). Document the publisher identity contract: repeating a timestamp key requires the same payload, and new content requires a fresh timestamp key; do not add duplicate-key detection to the plain producer (still checking timescale match and `< 2^61` bounds).
- **JS (`@moq/net`):**
  - `Datagram { timestamp: Timestamp, payload: Uint8Array }` (no `sequence`).
  - `Datagram.Producer.write(datagram: Datagram): void` (replaces `append` and `insert`, mirroring `TrackProducer.writeFrame`, with the same publisher identity contract).
- **E2EE (`rs/moq-e2ee`, `js/e2ee`, and `drafts/draft-lcurley-moq-e2ee.md` / `moq-e2ee-01-wip`):**
  - Seal and open datagrams with 96-bit nonce `u64(timestamp.value()) || u32(0)` (rejecting `timestamp.value() > 2^53 - 1` as `Error::Identity` and duplicate keys as `Error::Reuse` before encryption, matching groups directly). Explicitly document that `moq-e2ee` targets `moq-lite-07+` and `moq-transport` datagram-only tracks and excludes lossy `lite-05/06` mixed-timescale conversions from protected delivery.
  - Key `DatagramWindow` duplicate suppression by `timestamp.value()`, drop `sequence` from E2EE `Datagram`, collapse E2EE `datagram::Producer` to `write(timestamp, plaintext)`, and update both Rust and JS E2EE implementations plus `moq-e2ee-01-wip` vectors/draft. Treat renaming `Event`'s `sequence` field to `timestamp` as temporary until [moq-e2ee finished format](/quest/m3/e2ee-format.md) deletes `Event` (and `e2ee-format.md` now derives the datagram key index from the timestamp identity's high bits). Update `MAX_DATAGRAM_HEADER` plus the stale `append`/`insert` and `Sequence` notes in [net-wrap README](/quest/m5/net-wrap/README.md) and [net-wrap e2ee](/quest/m5/net-wrap/e2ee.md).
- **`moq-ffi` (Swift, Kotlin, Go, Python, Dart, C++) and `libmoq` (C ABI):**
  - `MoqDatagram { timestamp: MoqTimestamp, payload: Vec<u8> }` (no `sequence`).
  - `MoqDatagramProducer::write(datagram: MoqDatagram) -> Result<()>` (replaces `append` and `insert`).
  - `moq_publish_datagrams_write(datagrams, payload, payload_size, timestamp) -> i32` (replaces `moq_publish_datagrams_append` and `moq_publish_datagrams_insert`) and drop `sequence` from the C `MoqDatagram` struct.

### Wire and transport updates

- **`moq-lite-07`:** Remove `Sequence (i)` from `Track Datagram` in `rs/moq-net/src/lite/datagram.rs`, `js/net/src/lite/datagram.ts`, `drafts/draft-lcurley-moq-lite.md`, and `doc/concept/moq-lite.md`.
- **`moq-lite-05/06` legacy bridge (kept for released `moq-ffi` / `libmoq` / `@moq/net` clients):**
  - Preserve existing `Stamp::wire` rescaling for the legacy `timestamp` field into the advertised `TRACK_INFO` timescale.
  - Carry an optional crate-private `legacy_sequence: Option<u64>` beside stored datagrams (populated only on `lite-05/06` ingress, never exposed on public `Datagram` or `lite-07` wire).
    - On `lite-05/06` -> `lite-05/06` relay hops, preserve `legacy_sequence` verbatim so released clients' loss counters and per-tick distinct sequences stay intact. Keep legacy `lite-05/06` traffic that relies on distinct sequences at one timestamp on a sequence-capable (`lite-05/06`) path during rollout until publishers upgrade to `lite-07`.
    - On `lite-07`/local -> `lite-05/06` hops (`legacy_sequence` is `None`), derive the legacy wire `sequence` from the **original unrescaled datagram timestamp key** (`datagram.timestamp.value()`) before `Stamp::wire` rescaling (rescaling only the legacy `timestamp` field), so distinct microsecond datagrams never collide onto one millisecond sequence and the sequence survives staggered joins and idle reopens without resetting to `0`.
  - Use the declared stream end (when a stream track exists) as a floor for the combined `SUBSCRIBE_END.group` exclusive boundary (`max(declared_stream_end, max_sent_datagram_sequence + 1)`), stop/cap datagram forwarding once `SUBSCRIBE_END` is sent, and before `SUBSCRIBE_END` emit `SUBSCRIBE_DROP(error = 0)` for any unused key spans in `declared_stream_end..combined_end` (excluding the datagram sequences actually sent, and never dropping keys `< declared_stream_end` where stream groups may still be in flight) so sparse datagram keys never make released `libmoq` wait out the tail grace while preserving the real stream boundary and in-flight stream groups.
- **`moq-transport` (`rs/moq-net/src/ietf/{publisher,subscriber}.rs` and `js/net/src/ietf/{publisher,subscriber}.ts`):**
  - When the source distinguishes track kinds (local broadcasts or `moq-lite-07` upstreams), serve `OBJECT_DATAGRAM` egress only for datagram-only tracks (skipping datagrams when a same-name stream track exists, preventing `(Group ID, 0)` collisions and timescale mismatches). For those datagram-only tracks, advertise the datagram track's own `ID_TIMESCALE` on `SUBSCRIBE_OK` (omitted when untimed) and emit `OBJECT_DATAGRAM` with `group_id = datagram.timestamp.value()` and `object_id = 0` (fixing the contradiction with `draft-lcurley-moq-timestamp.md`).
  - When the source does not distinguish track kinds (`moq-transport` or `lite-05/06` upstreams, where an accepted upstream `SUBSCRIBE` always creates a stream handle even for datagram-only tracks), preserve datagram forwarding AND preserve the incoming wire datagram identity (`legacy_sequence` for `lite-05/06` upstreams, or the incoming `OBJECT_DATAGRAM.group_id` for `moq-transport` upstreams) on `OBJECT_DATAGRAM.group_id` rather than substituting `datagram.timestamp.value()`, so `moq-transport` relay chains keep delivering datagram-only tracks and legacy `lite-06` stream+datagram tracks cannot collide on `(Group ID, 0)`.
  - On ingress, decode `timestamp` from `OBJECT_DATAGRAM.group_id` under the subscription's timing (retaining the raw `group_id` as the crate-private wire identity for kindless forwarding). Update `doc/concept/standard.md` to match.
- Run `just check` and `just test interop --all`, including tests for:
  - timed and untimed datagram-only tracks across `moq-lite-07` and `moq-transport` draft-23,
  - a 2-hop `moq-transport` relay chain forwarding a datagram-only track and a `lite-06` -> `moq-transport` mixed track preserving distinct stream/datagram identities,
  - released `lite-05/06` datagram interop (`libmoq` / `moq-ffi` wire behavior), including two distinct payloads at one tick across a `lite-06 -> relay -> lite-06` chain, staggered joins across an idle interval, mixed ms/us unrescaled legacy sequences, and `SUBSCRIBE_END` + `SUBSCRIBE_DROP` with sparse datagram keys and an in-flight stream group,
  - Rust and JS E2EE datagram tests with timestamp nonces.

Public API (breaking): `Datagram` drops `sequence`, and `datagram::Producer` replaces `append`/`insert` with `write` across Rust, JS, `moq-e2ee`, `js/e2ee`, `moq-ffi`, `libmoq`, and language bindings; `moq-transport` suppresses same-name mixed datagram egress for kind-aware sources. Wire (breaking on `moq-lite-07-wip` and `moq-e2ee-01-wip`): `Track Datagram` drops `Sequence (i)` and E2EE datagram nonces key off `timestamp.value()`.

## Related

- [Serve relayed lite-07 datagram tracks to moq-transport subscribers](/quest/m3/ietf-relayed-datagrams.md) - fixes relayed lite-07 datagram-only tracks returning `DOES_NOT_EXIST` to `moq-transport` subscribers
- [moq-e2ee publishes its finished format](/quest/m3/e2ee-format.md) - deletes temporary `Event` edits and derives datagram key index from timestamp identity
