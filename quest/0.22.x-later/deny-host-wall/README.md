# Deny unmocked kio::clock::wall() reads in unit tests

## Goal

Make unit tests that resolve `kio::clock::wall()` to the unpaused host fallback (without an installed `Manual` clock, `Sim`, paused Tokio, or an explicit `kio::clock::host_time()` opt-out) fail under `just rs test`, closing the host-clock leak observed in 2/9 ablation replicates (`B3`, `C3`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Turn the recurring unmocked `kio::clock::wall()` failure mode from the ablation into an automated test guard rather than prose (rejected: relying on `REVIEW.md` or `AGENTS.md` reminders).

Decided 2026-12-07 (maintainer, [moq-dev/moq#10995](https://github.com/moq-dev/moq/pull/10995#issuecomment-7499479292), updated [here](https://github.com/moq-dev/moq/pull/10995#issuecomment-7500401120)):

- ✅ Land the guard dormant and split the remaining work as this epic with one child quest per root cause, so they can run in parallel; [Enable the guard](/quest/0.22.x-later/deny-host-wall/enable.md) requires the others (rejected: fixing all 1191 caught tests in the guard's PR; one sequential `[L]` quest).

The guard, from [moq-dev/moq#10995](https://github.com/moq-dev/moq/pull/10995): `kio` exits a test process (code 101, with a backtrace) on a host wall read when `KIO_DENY_HOST_WALL=1` is set (the `runtime_wall()` unpaused fallback, `Clock::current()` captured on the host, and a bare `Deadlines` queue; paused Tokio, `Manual`, `Sim`, and `host_time()` pass; also without the `runtime` feature). `rs/justfile` does not set it until the last child.

Every child fixes its tests at the root (a mocked clock, or `host_time()` for real-socket or real-process tests), never by unsetting the variable. Each child also clears `KIO_DENY_HOST_WALL` beside `KIO_DENY_HOST_TIMERS` in the spawned-process tests of the crates it touches, since a spawned binary reads the host wall legitimately. Verify a child with `KIO_DENY_HOST_WALL=1 just rs test --no-fail-fast` scoped to its crates (the guard exits the test process, so fail-fast stops the run at the first one): its group's tests no longer appear. The counts come from a 2026-12-07 census grouped by the first non-`kio` frame; about 10 caught tests fall outside the named groups, and [Enable the guard](/quest/0.22.x-later/deny-host-wall/enable.md)'s straggler pass covers them.

## Waiting

- moq-dev/moq: the dormant guard lands with [moq-dev/moq#10995](https://github.com/moq-dev/moq/pull/10995); check it merged before starting a child (`gh pr view 10995 --json state`), then delete this item
