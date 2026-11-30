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
device's does, returns once its sessions are gone, and `Listener::close()`
(`rs/moq-tokio/src/server.rs`) keeps its promise to release the socket even
while the application holds sessions.

## Plan

The embedded relay's hang is fixed: a connection whose driver ends for any
reason (a panic `panic::isolate` caught, its task dropped by its runtime, a
failed socket poll, a dead endpoint) now tells its endpoint it is drained
(`ConnectionDriver::drop`, `rs/moq-tokio/src/quic/driver/connection.rs`), exactly
once, so `Listener::close()` no longer waits in `wait_all_draining` on a
connection the application still holds. moq-quic reuses a freed
`ConnectionHandle`, so `State` latches whether the endpoint heard Drained, and
the driver and `State::drop` share the one report.

It did not remove kixel's stall. On 2026-11-29, with kixel's `moq` pinned at
`e1034116c9` (this fix's merge,
[kixel-ai/kixel.ai#386](https://github.com/kixel-ai/kixel.ai/pull/386)), kixel's
load recipe still stalled 2 of 960 runs, against 4 of 896 before the fix: in
each, a revoked device's embedded relay logged `drain ended with every session
gone; exiting` and `Relay::run` never returned, the same shape as before. 640
more runs with the trace points below caught no stall, so which step waits is
not yet seen.

The earlier trace points (only aggregate counts: `senders`, `draining`,
`pending_accepts`, `incoming`) cannot tell which connection is stuck or why,
and 640 traced runs caught no stall (at ~0.2% per run, a few hundred clean runs
prove nothing).

Updated 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes and
drain-exit audit): ✅ keep this quest in `m3` and replace aggregate-count-only
tracing with automatic per-connection stall diagnostics and direct hypothesis
testing (rejected: keeping count-only trace points).

Diagnostic and fix plan:
1. **Automatic stall watchdog and per-connection state dump:** instrument
   `Relay::run` (`rs/moq-relay/src/relay.rs`) and `wait_all_draining`
   (`rs/moq-tokio/src/quic/driver/endpoint.rs`) with a watchdog (e.g. after 5 s
   in shutdown) that logs:
   - Which `Relay::run` shutdown step is active (`cluster.close`,
     `server.close` / `streams.shutdown` / `quic.shutdown`, `peers.close`,
     `workers.shutdown`, `uring.shutdown`).
   - For every non-drained connection in `senders`: its `ConnectionHandle`,
     side (client/server), whether `ConnectionEvent::Close` was sent and
     processed, its `moq-quic` state and `Timer::Close` (`3 * pto`) deadline,
     and when its `ConnectionDriver` was last polled.
   - A tokio task dump (`tokio::runtime::Handle::dump`, under `tokio_unstable`
     in the repro run) to show where the stuck task is parked.
2. **Test the dismissed hypotheses directly:**
   - A `ConnectionDriver` that is still alive (not dropped) but never polled
     again due to a missed wakeup or `Timer::Close` / `3 * pto` wait when the
     peer stops echoing `CONNECTION_CLOSE` (`rs/moq-quic/src/connection/mod.rs:1789-1806`).
   - `EndpointDriver` (`rs/moq-tokio/src/quic/driver/endpoint.rs:147-154`)
     lacking `panic::isolate`, and the `Endpoint::poll_accept` -> `Incoming::accept`
     handoff window before `pending_accepts` is incremented.
3. **Verification standards:**
   - Size any loaded-repro run budget to the observed ~0.2% failure rate (at
     least ~1,500+ runs for 95% confidence, or capture via the automatic
     watchdog), using kixel's reproducer (`quest/m1/fleet/load-flakes.md` there:
     16 copies each of `approval::cloud` and `approval::self_rooted`, 10
     rounds, beside 40 busy loops; stall = revoked daemon not logging
     `waiting for \`kixel up\`` within 20 s).
   - Write deterministic unit tests with mocked time (not 5 s real-socket
     timeouts) and assert any handle-reuse invariant directly.
   - Do not cap the whole shutdown with a timeout.

Also unknown is whether the mesh replay's `hung` relays (twice, a relay
still running 20 s after `drain deadline force-closed sessions; exiting`) were
the same early driver exit. No hung relay is in hand to inspect, and the
deterministic path (`rs/moq-relay/tests/integration/shutdown_signal.rs`'s
straggler, force-closed at the deadline) exits. Whether kixel's earlier hangs were a driver
panic (`moq_tokio::panic` "owned task panicked") is likewise unseen.

If the nightly mesh replay (`test/mesh-replay/README.md`'s `hung`) still reports
a relay that logged the deadline line and kept running, take a
stack dump or a log line after each step of `Relay::run` (`cluster.close()`,
`server.close()`, the peers listener's `close()`, the QUIC and io_uring workers'
`shutdown()`) from it, and fix the step that waits; do not cap the whole shutdown
with a timeout.

The earlier fix,
[moq-dev/moq#9213](https://github.com/moq-dev/moq/pull/9213) (`3728b964d2`),
made a draining relay exit once nothing reads through its dialed links.

Decided 2026-11-25 (maintainer, `/quest-plan`): ✅ keep (rejected: drop).

Decided 2026-11-29 (maintainer, kixel's `/quest-run`): ✅ fold kixel's hang into
this quest (rejected: a separate quest for `Server::close()`), since both are a
step of `Relay::run`'s shutdown that never ends; and ✅ no GitHub issue, since
the maintainer plans moq's work as quests.

Decided 2026-11-29 (maintainer, kixel's `/quest-run`): ✅ the stall kixel still
sees after the fix is tracked here (rejected: driving the moq-tokio fix from
kixel's quest), so this quest is open work again rather than a wait for clean
nights.

## Related

- [moq-dev/moq#8596](https://github.com/moq-dev/moq/pull/8596) - the restart beside a draining relay, whose old process this keeps alive
