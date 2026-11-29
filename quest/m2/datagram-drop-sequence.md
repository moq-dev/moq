# [M] Drop sequence numbers from datagram tracks and key datagrams by timestamp

## Goal

Every `moq-lite-07` datagram carries a single key, `Timestamp` (media ticks when `Timescale > 0`, or a bare integer key when `Timescale == 0`), matching `Group Start` and `moq-transport`'s `OBJECT_DATAGRAM.Group ID`:

- `moq-lite-07` `Track Datagram` removes `Sequence` (`Type = 0x0 | Subscribe ID | Timestamp | Payload`).
- `Datagram` drops its `sequence` field and `datagram::Producer` collapses `append` + `insert` into a single `write` mirroring `write_frame` across Rust (`moq-net`, `moq-e2ee`), JS (`@moq/net`, `@moq/e2ee`), `moq-ffi`, `libmoq`, and all language bindings.
- `moq-e2ee` derives datagram AEAD nonces from a canonical reduced-rational encoding of `Timestamp` that is invariant under exact timescale conversion across bridges.
- `moq-transport` egress (`rs/moq-net/src/ietf/publisher.rs` and `js/net/src/ietf/publisher.ts`) writes `OBJECT_DATAGRAM.group_id` in the subscription's advertised timescale (matching `draft-lcurley-moq-timestamp.md` on timed tracks and carrying the bare key on untimed tracks) and omits datagrams that would collide with a same-name stream group's `(Group ID, 0)` object identity.
- `moq-lite-05/06` datagram bridges preserve rescaling into the advertised `TRACK_INFO` timescale, assign each datagram a stable track-level legacy `sequence` across subscriptions, and derive each subscription's `SUBSCRIBE_END.group` from the sequences and group keys actually sent.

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
  - Derive the 96-bit datagram AEAD nonce from an immutable canonical form of `Timestamp` that survives exact timescale conversion:
    - For timed datagrams (`value / scale` seconds), reduce to lowest terms with `g = gcd(value, scale)`, giving `num = value / g` and `den = scale / g` (e.g., `2_000_000` us and `2000` ms both reduce to `(2, 1)`), reject `num > 2^53 - 1` or `den > u32::MAX` as `Error::Identity` before encryption, and encode the 96-bit nonce as `u64(num) || u32(den)`.
    - For untimed datagrams (`scale == None`), use `u64(value) || u32(0)` (disjoint from all timed datagrams, which have `den >= 1`), rejecting `value > 2^53 - 1` as `Error::Identity`.
  - Enforce monotonic allocation (`Claim`) by exact rational order (`num1 * den2 < num2 * den1` in `u128` / `BigInt`) on timed tracks and `value` order on untimed tracks, refusing duplicate keys (`Error::Reuse`) before encryption, and key `DatagramWindow` duplicate suppression by `(num, den)`.
  - Update both Rust and JS E2EE readers/writers and the `moq-e2ee-01-wip` draft/vectors, drop `sequence` from E2EE `Datagram` and `Event` types, collapse E2EE `datagram::Producer` to `write(timestamp, plaintext)`, and update `MAX_DATAGRAM_HEADER` plus the stale `append`/`insert` and `Sequence` notes in [net-wrap README](/quest/m5/net-wrap/README.md) and [net-wrap e2ee](/quest/m5/net-wrap/e2ee.md).
- **`moq-ffi` (Swift, Kotlin, Go, Python, Dart, C++) and `libmoq` (C ABI):**
  - `MoqDatagram { timestamp: MoqTimestamp, payload: Vec<u8> }` (no `sequence`).
  - `MoqDatagramProducer::write(datagram: MoqDatagram) -> Result<()>` (replaces `append` and `insert`).
  - `moq_publish_datagrams_write(datagrams, payload, payload_size, timestamp) -> i32` (replaces `moq_publish_datagrams_append` and `moq_publish_datagrams_insert`) and drop `sequence` from the C `MoqDatagram` struct.

### Wire and bridge rules

- **`moq-lite-07`:** Remove `Sequence (i)` from `Track Datagram` in `rs/moq-net/src/lite/datagram.rs`, `js/net/src/lite/datagram.ts`, `drafts/draft-lcurley-moq-lite.md`, and `doc/concept/moq-lite.md`.
- **`moq-lite-05/06` bridge:**
  - Preserve existing `Stamp::wire` rescaling so bridged datagrams encode `timestamp` in the subscription's advertised `TRACK_INFO` timescale (even when a same-name stream and datagram track use different timescales; drop datagrams that cannot rescale into the advertised timescale).
  - Assign each stored datagram a private, stable track-level legacy sequence in `datagram::State` (reusing its shared buffer ordinal `state.offset + idx`, never exposed on the public `Datagram` struct) so two `lite-06` subscribers joining the same track at different times receive the exact same legacy `sequence` for the same datagram. Compute each subscription's `SUBSCRIBE_END.group` from the high-water mark of the stream group keys and legacy datagram sequences actually sent on that subscription so released `lite-06` clients never reject a clean `SUBSCRIBE_END`. On ingress, discard the legacy `sequence` and read `timestamp`.
- **`moq-transport` bridge (`rs/moq-net/src/ietf/publisher.rs` and `js/net/src/ietf/publisher.ts`):**
  - Rescale each datagram's `timestamp` into the subscription's advertised `ID_TIMESCALE` (the datagram track's own timescale on a datagram-only subscription, or the stream track's advertised timescale on a mixed same-name subscription) and write that value to `OBJECT_DATAGRAM.group_id` (fixing the timed datagram contradiction with `draft-lcurley-moq-timestamp.md`, where `group_id` previously sent `sequence`). On an untimed subscription (`ID_TIMESCALE` absent), emit the bare unscaled key; on a mixed same-name subscription where one half is timed and the other is untimed (or a datagram timestamp cannot be rescaled cleanly), drop the unconvertible datagrams rather than emitting wrong-unit `Group ID`s.
  - Prevent duplicate object identities on mixed same-name `moq-transport` tracks: because stream groups start at `(Group ID = group.start, Object ID = 0)` and `OBJECT_DATAGRAM` uses `Object ID = 0`, stream groups take precedence and the bridge explicitly omits any datagram whose rescaled `Group ID` matches a known or emitted stream group on that subscription (`track.has_group(group_id)` or sent stream groups). Document that publishers mixing both kinds under one name for `moq-transport` peers must keep stream group starts and datagram timestamps disjoint if both must be delivered.
  - On ingress, continue decoding `timestamp` from `OBJECT_DATAGRAM.group_id` under the subscription's timing.
- Update `just check` and `just test interop --all`, including tests for:
  - timed datagrams across `moq-lite-07` and `moq-transport` draft-23,
  - mixed-timescale same-name bridging and aligned timestamps (e.g., stream group at `2000` ms + same-name datagram at `2_000_000` us, verifying the colliding datagram is omitted rather than emitting a duplicate `(2000, 0)` object identity),
  - E2EE interop across exact cross-timescale conversion (`2_000_000` us sealed, `2000` ms bridged and opened cleanly in Rust and JS),
  - two `lite-06` subscribers joining a datagram track at different times (receiving identical legacy sequences for shared datagrams and accepting `SUBSCRIBE_END` cleanly).

Public API (breaking): `Datagram` drops `sequence`, and `datagram::Producer` replaces `append`/`insert` with `write` across Rust, JS, `moq-e2ee`, `js/e2ee`, `moq-ffi`, `libmoq`, and language bindings. Wire (breaking on `moq-lite-07-wip` and `moq-e2ee-01-wip`): `Track Datagram` drops `Sequence (i)` and E2EE datagram nonces use reduced-rational `(num, den)` from `Timestamp`.

## Related

- [Serve relayed lite-07 datagram tracks to moq-transport subscribers](/quest/m3/ietf-relayed-datagrams.md) - fixes relayed lite-07 datagram tracks not being resolved for `moq-transport` subscribers
