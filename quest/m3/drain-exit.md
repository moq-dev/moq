# [S] A relay exits promptly once its shutdown closes its sessions

## Goal

A `moq-relay` whose drain deadline force-closes the sessions still open exits
within a bounded, small time after it logs `drain deadline force-closed
sessions; exiting` (`Observer::drained`, `rs/moq-relay/src/shutdown.rs`). Twice in
the mesh replay, a relay logged that line and was still running 20 s later, so
the replay counted it `hung` and killed it. Under systemd it would run until its
stop timeout and then be killed, slowing every restart by that timeout.

The same holds for every exit of `Relay::run` (`rs/moq-relay/src/relay.rs`),
not only the deadline's: an embedded relay that retires, as a revoked kixel
device's does, returns once its sessions are gone, and `Server::close()`
(`rs/moq-tokio/src/server.rs`) keeps its promise to release the socket even
while the application holds sessions.

## Plan

The embedded relay's hang is fixed: a connection whose driver ends for any
reason (a panic `panic::isolate` caught, its task dropped by its runtime, a
failed socket poll, a dead endpoint) now tells its endpoint it is drained
(`ConnectionDriver::drop`, `rs/moq-tokio/src/quic/driver/connection.rs`), exactly
once, so `Server::close()` no longer waits in `wait_all_draining` on a
connection the application still holds. moq-quic reuses a freed
`ConnectionHandle`, so `State` latches whether the endpoint heard Drained, and
the driver and `State::drop` share the one report.

What is still unknown is whether the mesh replay's `hung` relays (twice, a relay
still running 20 s after `drain deadline force-closed sessions; exiting`) were
the same early driver exit. No hung relay is in hand to inspect, and the
deterministic path (`rs/moq-relay/tests/integration/shutdown_signal.rs`'s
straggler, force-closed at the deadline) exits. Whether kixel's hang was a driver
panic (`moq_tokio::panic` "owned task panicked") is likewise unseen.

If the nightly mesh replay (`test/mesh-replay/README.md`'s `hung`) or kixel's load
tests still report a relay that logged the deadline line and kept running, take a
stack dump or a log line after each step of `Relay::run` (`cluster.close()`,
`server.close()`, the peers listener's `close()`, the QUIC and io_uring workers'
`shutdown()`) from it, and fix the step that waits; do not cap the whole shutdown
with a timeout. Otherwise delete this quest.

The earlier fix,
[moq-dev/moq#9213](https://github.com/moq-dev/moq/pull/9213) (`3728b964d2`),
made a draining relay exit once nothing reads through its dialed links.

Decided 2026-11-25 (maintainer, `/quest-plan`): ✅ keep (rejected: drop).

Decided 2026-11-29 (maintainer, kixel's `/quest-run`): ✅ fold kixel's hang into
this quest (rejected: a separate quest for `Server::close()`), since both are a
step of `Relay::run`'s shutdown that never ends; and ✅ no GitHub issue, since
the maintainer plans moq's work as quests.

## Waiting

- moq-dev/moq: after the fix ships, the nightly mesh replay and kixel's load tests report no relay left running after its deadline line; check the nightly `hung` count, and delete this quest once none appears across several nights

## Related

- [moq-dev/moq#8596](https://github.com/moq-dev/moq/pull/8596) - the restart beside a draining relay, whose old process this keeps alive
