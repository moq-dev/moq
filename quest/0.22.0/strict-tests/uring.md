# [M] io_uring tests run on the manual clock

## Goal

Every `rs/moq-uring` test passes under strict `vango test`: 107 of 177 failed on Linux on 2026-12-22.

## Plan

Follow the [epic's rules](/quest/0.22.0/strict-tests/README.md).

All of them stop in `io_uring_enter`: `Worker` parks with an absolute kernel timeout for its next deadline (`src/worker.rs`), and it expires. Nearly every integration test failing (77 of 78, plus 29 library tests and `allocations`) points to one shared cause, so fix the fixture before any single test.

- `worker::tests::manual()` already builds a worker on `kio::clock::Manual`, whose parks take no kernel timeout, and `a_manual_clock_wakes_the_parked_worker` proves advancing it wakes the worker. Move that constructor to where the unit and integration tests (`tests/integration/support.rs`) can both use it, and make it their default. Some tests build a worker directly, such as `an_endpoint_runs_on_the_worker_that_adopted_its_socket` on its own thread, so give those the clock too.
- Advance the clock in tests about a deadline, idle timeout or pacing. Await the completion elsewhere.
- `udp::test` (12) needs real sockets but no timer.
- `worker::tests::deadline_fires_at_park` waits 50 ms for the kernel to fire a timeout. Decided 2026-12-22 (maintainer): ✅ replace it with a check of the timeout value handed to the kernel (rejected: running it nightly; doing both). Split building the `io_uring_enter` arguments out of `Worker::maybe_park`, and check that an armed deadline on the host clock gives that deadline as a `CLOCK_MONOTONIC` time with the `ABS_TIMER` flag, and that no deadline gives no timeout. See it fail with a relative time or without the flag.

Public API: none. Wire: none.

## Hosts

- linux - io_uring
