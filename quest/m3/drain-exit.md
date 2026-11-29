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

Reproduce first: a drained relay holding a session that ignores the GOAWAY until
the deadline, as `rs/moq-relay/tests/integration/drain_dialed.rs` sets up for
dialed links, and check that the process exits. The mesh replay's `hung`
check (`test/mesh-replay/README.md`) is the second signal.

After that log line, `Relay::run` (`rs/moq-relay/src/relay.rs`) still awaits
`cluster.close()`, `server.close()`, the peers listener's `close()`, and the QUIC
and io_uring workers' `shutdown()`, and `main` then drops the Tokio runtime,
which waits for blocking tasks. One of those waiting on a force-closed
connection, or on a task nothing cancels, would hold the exit. Find which one
from the hung relay (a stack dump, or a log line after each step), and fix that
step so it ends once the deadline has passed, rather than capping the whole
shutdown with a timeout.

The earlier fix,
[moq-dev/moq#9213](https://github.com/moq-dev/moq/pull/9213) (`3728b964d2`),
made a draining relay exit once nothing reads through its dialed links; this is
the path where the deadline fires first.

Decided 2026-11-25 (maintainer, `/quest-plan`): ✅ keep (rejected: drop).

Found 2026-11-29 by kixel-ai/kixel.ai's load tests
([kixel-ai/kixel.ai#382](https://github.com/kixel-ai/kixel.ai/pull/382), quest
`quest/m1/fleet/load-flakes.md` there), at moq `13be14703e`: in 6 of 896 loaded
runs a revoked device's embedded relay never finished `Relay::run`. With every
session gone, `cluster.close()` returned in 0.2 ms, but `server.close()` sat in
the endpoint's `wait_all_draining` (`rs/moq-tokio/src/quic/driver/endpoint.rs`)
at `senders=1 draining=0 pending_accepts=0 incoming=0` until the test gave up:
one accepted connection never reported draining after the close.

On `main` (`95165ab3f`), `wait_all_draining` learns a connection is done only
from its driver's Draining or Drained events, or from `State::drop`
(`rs/moq-tokio/src/quic/driver/connection.rs`) once the application drops its
last handle. `ConnectionDriver::drop` wakes local waiters but tells the endpoint
nothing, so a driver that ends early while something still holds the connection
(a panic caught by `panic::isolate`, or its task dropped by its runtime) leaves
exactly that state. A probe reproduced it on `main`: a server holds the
`Connecting` from `incoming.accept()`, poisons it so its driver panics, and
`server.close(..)` never returns; a driver that keeps running always drains
within 3 PTO through its close timer, and a failed send does not end one early
(`Slot::poll_send` swallows all but an unreachable peer's, which moq-quic
handles; only an error from the socket's writability poll would).
Whether kixel's hang was a driver panic (it logs `moq_tokio::panic` "owned task
panicked") or another early exit is not yet known.

So start at `server.close()`: make a connection whose driver ends, for any
reason, count as drained to its endpoint exactly once (`State::drop` still sends
its own Drained, and moq-quic's endpoint reuses a freed `ConnectionHandle`, so a
second Drained would remove the connection that took it), and rule that in or
out as the cause of the mesh replay's `hung` relays before looking at the later
steps.
Decided 2026-11-29 (maintainer, kixel's `/quest-run`): ✅ fold kixel's hang into
this quest (rejected: a separate quest for `Server::close()`), since both are a
step of `Relay::run`'s shutdown that never ends; and ✅ no GitHub issue, since
the maintainer plans moq's work as quests.

## Related

- [moq-dev/moq#8596](https://github.com/moq-dev/moq/pull/8596) - the restart beside a draining relay, whose old process this keeps alive
