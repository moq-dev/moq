# [M] kuic parses RFC 10069's frames and transport parameter

## Goal

kuic encodes and decodes every RFC 10069 frame (PATH_ACK and PATH_ACK_ECN,
PATH_ABANDON, PATH_STATUS_BACKUP and PATH_STATUS_AVAILABLE,
PATH_NEW_CONNECTION_ID, PATH_RETIRE_CONNECTION_ID, MAX_PATH_ID,
PATHS_BLOCKED, PATH_CIDS_BLOCKED) and the `initial_max_path_id` transport
parameter, and fuzzes them. Nothing sends them yet: a connection rejects a
multipath frame as `main` does, never sends the parameter, and has no new
public API.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)). Lift from its head
`540565525`:

- A crate-private `rs/kuic/src/path.rs` with only `Id` and `Status`; the
  rest of that module and `pub mod path` stay with the protocol.
- `frame.rs`: the frame types, `Frame::PathAck` with its `Ack` boxed so
  `Frame` stays 112 bytes, the path field on `NewConnectionId` and
  `RetireConnectionId`, the encoders, and `Iter::new(payload, multipath)`
  rejecting every multipath frame when `multipath` is false. Keep the
  `multipath_coding` and `multipath_frames_need_multipath` tests.
- `transport_parameters.rs`: `initial_max_path_id` (`0x3e`) read and
  written, with its duplicate and `u32::MAX` checks and their tests.
  `TransportParameters::new` leaves it unset.
- `fuzz.rs`: the frame target reads multipath frames and validates PATH_ACK
  ranges.
- Call sites passing `false` or `None`.

One wire difference from `main`: a peer that sends `0x3e` twice, or over
`2^32 - 1`, now fails the handshake with TRANSPORT_PARAMETER_ERROR, where
`main` skipped it as unknown. That is RFC 10069's rule and PR 9897's
behavior; say so in the PR's Impact.

Encoders called only by tests until the protocol lands carry
`#[allow(dead_code, reason = ...)]` naming the quest that calls them, not
`#[expect]`, which `--all-targets` trips.

The outside review should look hardest at the `multipath == false` gate
(no frame type slips past it), path ID bounds, PATH_ACK range scanning and
the allocation per PATH_ACK under a flood of tiny frames, and
PATH_NEW_CONNECTION_ID's `retire_prior_to` and length bounds.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Related

- [Per-path packet protection](/quest/m3/quic-multipath/packet-keys.md) - uses `path::Id`
- [The endpoint's per-path maps](/quest/m3/quic-multipath/endpoint-paths.md) - uses `path::Id`
