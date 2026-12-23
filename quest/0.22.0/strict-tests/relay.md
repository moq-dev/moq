# [L] Relay tests stop waiting on real time

## Goal

Every `rs/moq-relay` test passes under strict `vango test`: 83 of 680 failed on Linux on 2026-12-22.

## Plan

Follow the [epic's rules](/quest/0.22.0/strict-tests/README.md).

- **Integration** (`tests/integration/`, 70 failures, 65 on real time): most in `runtime_uring` (14), `refusals` (10), `handoff` (7), `shutdown_signal` (5), `wire_stats` (4), `drain_dialed`, `embed` and `tenant_matrix` (3 each). They start real relays on loopback, whose idle, keepalive, retry and drain timers expire while the test waits. Give the shared relay fixture a `Manual` clock, then advance it only in tests about a timer, such as drain and handoff deadlines. `a_relay_no_successor_takes_over_from_drains` waits out a drain in a separate relay process, which the fixture's clock can't reach, so check that deadline in process. Await the refusal, stats update or closed session itself.
- **Drills** (`tests/drills.rs`, 6 failures): these inject loss, stalls and kills, so move them onto the simulator that `tests/integration/quic_sim.rs` already uses. Keep one loopback case where a real socket is what it covers.
- **Library** (7 failures): `uring::tests::worker` (3) needs the manual-clock worker, and `web::tests` (2) and `cluster::tests` (1) need the clock. `config::tests::repository_configs_load` runs `git ls-files` in the checkout, so find what the sandbox denies it, or list the files without git.
- **Files** (5 of the integration failures): `bitrate_caps.rs` calls `tempdir_in("/tmp")` and `smoke.rs` binds `/tmp/moq-internal-*.sock`. Both want a path short enough for a Unix socket: use the scratch directory, binding by a relative or `/proc/self/fd` path if it is too long.
- **macOS**: `shutdown_signal.rs` also fails there. Await the relay's own shutdown event after the signal.

`io_uring` waits pass an absolute timeout to the kernel, so the `uring` cases depend on the clock that [the uring quest](/quest/0.22.0/strict-tests/uring.md) uses. That clock already exists, so neither quest blocks the other.

Public API: none. Wire: none.
