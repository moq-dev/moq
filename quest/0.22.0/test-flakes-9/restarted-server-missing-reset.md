# [M] Fix missing stateless reset after server or relay restart

## Goal

The cause of the missing stateless reset after a server or relay restart is found and fixed, with a deterministic test that fails without the fix.

Non-goals: masking the failure by raising or removing the 1 s timeout (a missing reset sits until the 30 s idle timeout) or adding retries; reproducing by loading the host CPU; changing public APIs or wire format.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13466](https://github.com/moq-dev/moq/issues/13466) and [moq-dev/moq#13545](https://github.com/moq-dev/moq/issues/13545). Both show the same 1 s missing-reset failure signature after restart and may reflect a real product bug in `kuic` or `moq-tokio`'s UDP driver rather than a test-only flake.

### Code context

- `rs/moq-tokio/tests/integration/reset_secret.rs:140`: `a_restarted_server_resets_its_predecessors_connections` crashes the server runtime, starts a successor on the same port with the same `listen.reset.secret`, writes 64 bytes on a new uni stream from the old client, and expects `driver::connection::Error::Reset` within 1 s.
- `rs/moq-relay/tests/integration/cluster_reset.rs:138`: `a_restarted_cluster_listener_resets_its_predecessors_links` runs the same crash/restart/write sequence on a relay's cluster listener and expects `Reset` within 1 s.
- `rs/kuic/src/endpoint.rs:384-460`: `Endpoint::handle_event` drops unknown-connection packets that carry a long header, fail `local_cid_generator.validate(dst_cid)`, have an empty `dst_cid`, are rate-limited by `resets.limited(...)`, or are shorter than `MIN_PADDING_LEN + RESET_TOKEN_SIZE + 1`.
- `rs/kuic/src/config/endpoint.rs`: `min_reset_interval` defaults to 1 ms when `reset_secret` is configured, making reset rate limiting unlikely for a single connection.
- `rs/kuic/src/tests/mod.rs:636`: `restarted_server_resets` is the simulated `Pair` baseline.

### Approach

1. **Reproduce deterministically on the simulated network**:
   - Exercise restart scenarios on `rs/kuic/src/tests/mod.rs` (`restarted_server_resets`) and/or `moq_tokio::quic::driver::sim` with targeted packet drops, delays, reordering, and restart races (such as packets sent while the successor is binding/polling, small ACK/PTO probes, CID rotation, or driver `DatagramEvent::Response` handling), logging every ignored datagram and reset response path until the missing-reset behavior reproduces deterministically.
   - Check both `kuic` endpoint/connection handling and `moq-tokio`'s endpoint driver and test restart synchronization.
2. **Fix the root cause**:
   - Fix the defect in `rs/kuic`, `rs/moq-tokio`, or `rs/moq-relay` (if `rs/kuic` changes, record the carried change in `rs/kuic/README.md` per `CONTRIBUTING.md`).
3. **Lock in a deterministic regression test**:
   - Add a deterministic simulated test that fails without the fix and passes with it.
   - Verify both `rs/moq-tokio/tests/integration/reset_secret.rs` and `rs/moq-relay/tests/integration/cluster_reset.rs` pass reliably.

Public API: none. Wire: none.

## Closes

- [#13466](https://github.com/moq-dev/moq/issues/13466)
- [#13545](https://github.com/moq-dev/moq/issues/13545)

## Related

- [Relay tests stop waiting on real time](/quest/0.24/strict-tests/relay.md) - strict Vango `moq-relay` tests
- [Transport tests stop waiting on real time](/quest/0.24/strict-tests/tokio.md) - strict Vango `moq-tokio` tests
