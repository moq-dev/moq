# [S] Fix io_uring relay bitrate cap transfer stall

## Goal

`uring::admission_opens_the_window_and_enforces_caps` in `rs/moq-relay/tests/integration/bitrate_caps.rs` completes its ~1 s capped transfer reliably without stalling past the 10 s timeout, diagnosing and fixing the underlying progress stall while keeping the lower-bound rate check and full `FRAME` size.

Non-goals: raising `TIMEOUT` blindly; shrinking `FRAME` inside the SETUP window; relaxing `elapsed >= LEAST`; masking the flake with retries; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-25 from [moq-dev/moq#14003](https://github.com/moq-dev/moq/issues/14003) (duplicate sighting in [moq-dev/moq#14002](https://github.com/moq-dev/moq/issues/14002)).

### Code context

- `rs/moq-relay/tests/integration/bitrate_caps.rs:19-26, 174-200, 441-463`: `uring::admission_opens_the_window_and_enforces_caps` runs a 1-worker `io_uring` relay on real sockets (`FRAME = 2 << 20`, `RATE = 8_000_000` bps, `LEAST = 700 ms`, `TIMEOUT = 10 s`). In `transfer` (lines `179-197`), `recv_group` succeeds and `group.read_frame()` times out at line `192` (`read_frame timeout`), meaning a ~1 s capped transfer stalled past 10 s.

### Approach

1. **Record connection stats on failure**: on `recv_group` or `read_frame` timeout, log publisher and subscriber QUIC connection stats (credit, `max_data`, bytes sent/received, pacing/stall counters) so any failure shows which side stalled and why.
2. **Reproduce deterministically**: pin to a single core (`taskset`) or use targeted instrumentation in the `io_uring` pacing/window path (never load the host CPU) to isolate why a capped `io_uring` transfer stalls after opening the group.
3. **Fix the root cause**: fix the stall in the `io_uring` relay or transfer path while keeping `FRAME` past the SETUP window and burst, keeping `elapsed >= LEAST`, and keeping `TIMEOUT` tight.

Public API: none. Wire: none.

## Closes

- [#14003](https://github.com/moq-dev/moq/issues/14003)
