# [S] Instrument and fix metrics_name_a_peer_that_left exit timeout

## Goal

Add `kio::clock::host_time()` and child-role/PID/stderr-on-timeout diagnostics
to `rs/moq-cli/src/integration/files.rs`, reproduce the zero-linger hang in
`integration::files::metrics_name_a_peer_that_left` under controlled contention
(e.g. `taskset`, never host CPU load), and fix any remaining player/publisher
finish race at its root cause without raising the 60 s timeout.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-12/README.md) (no raised
timeouts or retries, never load host CPU to reproduce, and reproduce before
fixing).

Evidence and code references:

- `rs/moq-cli/src/integration/files.rs:114-121`: `exits()` waits on
  `kio::clock::timeout(TIMEOUT, child.wait())` (60 s) and panics with
  `"{what} never exited"` without printing the child's PID or buffered stderr;
  `stderr()` (`files.rs:103-111`) only returns output once the child closes its
  stderr pipe.
- `rs/moq-cli/src/integration/files.rs:166-176`: `round_trip()` spawns the
  publisher and player, waits for the player in `exits()`, sends `SIGTERM` to
  the publisher, and waits for the publisher in `exits()`.
- `rs/moq-cli/src/integration/files.rs:356-374` and
  `rs/moq-cli/src/integration/mod.rs:47`: `files_play_back_directly_and_through_a_relay`
  starts `Relay::start(...)` (which calls `kio::clock::host_time()`), whereas
  `metrics_name_a_peer_that_left` runs directly over a Unix socket with
  `Duration::ZERO` linger and never calls `kio::clock::host_time()`. When
  `exits()` hits the 60 s deadline under `KIO_DENY_HOST_TIMERS=1`, `kio` aborts
  with a host-timer denial before `exits()` can identify which child stalled.
- `rs/moq-cli/src/play/file.rs:451-455`: after
  [#14850](https://github.com/moq-dev/moq/pull/14850) (which closed
  [#14817](https://github.com/moq-dev/moq/issues/14817)), `Presenting::run`
  breaks via `ended(player)` when `status.is_over() || player.broadcast_finished()`.
  A local `just ci` run on Linux aarch64 still hit the 60 s deadline after
  `#14850`, while focused and serial runs passed (~5-6 s).

Steps:

1. Call `kio::clock::host_time()` for the subprocess/Unix-socket round-trip
   path in `rs/moq-cli/src/integration/files.rs` so `KIO_DENY_HOST_TIMERS=1`
   does not abort ahead of the timeout message, lower `TIMEOUT` below
   nextest's 60 s default kill limit (`.config/nextest.toml:16`, e.g. to 30 s,
   which respects the no-raised-timeouts rule) so diagnostics print under
   `just check` and `just rs fast`, and update `exits()` (and its stderr
   reader) to report the child role, PID, exit/EOF state, and collected stderr
   on timeout.
2. Audit the zero-linger publisher finish/disconnect path and player
   `broadcast_finished()` / EOF drain path (`rs/moq-cli/src/play/file.rs:451-455`)
   and attempt to reproduce the hang under controlled contention
   (`taskset -c 0-1`, never loading host CPU).
3. If a remaining player/publisher finish race reproduces, fix the root cause
   and add a deterministic regression test. Fallback rule: if controlled
   reproduction cannot trigger a hang after auditing the zero-linger path, land
   the `kio::clock::host_time()` + child-role/PID/stderr-on-timeout
   instrumentation so the next occurrence pinpoints the stuck child, and keep
   `#14868` open (omit `Closes #14868` from that PR and move `#14868` to
   `## Related` / leave the remaining fix tracked) rather than closing it
   unfixed.
4. Verify with `KIO_DENY_HOST_TIMERS=1 just rs fast moq-cli 'test(integration::files::)'`
   and repeated `integration::files::metrics_name_a_peer_that_left` runs under
   `taskset -c 0-1`.

Public API: none. Wire: none.

## Closes

- [#14868](https://github.com/moq-dev/moq/issues/14868)
