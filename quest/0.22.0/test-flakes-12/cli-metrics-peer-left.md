# [S] Instrument and fix metrics_name_a_peer_that_left exit timeout

## Goal

Reproduce the zero-linger hang in
`integration::files::metrics_name_a_peer_that_left` under controlled contention
(e.g. `taskset`, never host CPU load), and fix any remaining player/publisher
finish race at its root cause without raising the timeout. Timeout
instrumentation is already landed for this reproduction.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-12/README.md) (no raised
timeouts or retries, never load host CPU to reproduce, and reproduce before
fixing).

Evidence and code references:

- `rs/moq-cli/src/integration/files.rs`: `exits()` waits on
  `kio::clock::timeout(TIMEOUT, child.wait())` (now 30 s) and reports the
  child's role, PID, exit state, stderr EOF state, and incrementally collected
  stderr on timeout.
- `rs/moq-cli/src/integration/files.rs:166-176`: `round_trip()` spawns the
  publisher and player, waits for the player in `exits()`, sends `SIGTERM` to
  the publisher, and waits for the publisher in `exits()`.
- `rs/moq-cli/src/integration/files.rs`: every subprocess round trip now calls
  `kio::clock::host_time()` before using real sockets or process timers, so
  `KIO_DENY_HOST_TIMERS=1` reaches the diagnostic timeout.
- `rs/moq-cli/src/play/file.rs:451-455`: after
  [#14850](https://github.com/moq-dev/moq/pull/14850) (which closed
  [#14817](https://github.com/moq-dev/moq/issues/14817)), `Presenting::run`
  breaks via `ended(player)` when `status.is_over() || player.broadcast_finished()`.
  A local `just ci` run on Linux aarch64 still hit the 60 s deadline after
  `#14850`, while focused and serial runs passed (~5-6 s).

Steps:

1. Audit the zero-linger publisher finish/disconnect path and player
   `broadcast_finished()` / EOF drain path (`rs/moq-cli/src/play/file.rs:451-455`)
   and attempt to reproduce the hang under controlled contention
   (`taskset -c 0-1`, never loading host CPU).
2. If a remaining player/publisher finish race reproduces, fix the root cause
   and add a deterministic regression test. Fallback rule: if controlled
   reproduction cannot trigger a hang after auditing the zero-linger path, land
   no speculative fix and keep `#14868` open until diagnostics catch another
   occurrence.
3. Verify with `KIO_DENY_HOST_TIMERS=1 just rs fast moq-cli 'test(integration::files::)'`
   and repeated `integration::files::metrics_name_a_peer_that_left` runs under
   `taskset -c 0-1`.

The zero-linger finish path was audited against the existing
`broadcast_finished()` and EOF drain logic from #14850. Controlled
`taskset -c 0-1` runs have not reached test execution because the shared host's
compiler-capacity gate has not completed the test executable. The timeout
instrumentation is already landed, and #14868 remains open for the remaining
reproduction and fix.

Public API: none. Wire: none.

## Related

- [#14868](https://github.com/moq-dev/moq/issues/14868) - remains open pending a reproduced finish race
