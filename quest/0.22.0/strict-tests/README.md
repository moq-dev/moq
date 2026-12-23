# Rust tests pass under strict Vango

## Goal

Every default Rust test passes under plain [`vango test`](https://github.com/kixel-ai/rust2/blob/main/vango/README.md#run-tests) on Linux and macOS, with no flag, so it can replace nextest.

Non-goals: switching the recipes, which [kixel-ai/rust2](https://github.com/kixel-ai/rust2) coordinates once this epic is done; ignored and nightly-only tests, which will run under stock `cargo test -- --ignored` once nextest is gone.

## Plan

Decided 2026-12-22 (maintainer), because strictness is "a forcing function to fix the tests instead of doing the slow thing":

- ✅ Strict default `vango test` replaces nextest for the full suites everywhere, so failing tests get rewritten (rejected: a host mode for the full suites; making that mode the default).
- ✅ Vango's `--no-sandbox` and `--real-time` are deleted once the suites pass (rejected: keeping `--real-time`; keeping both).
- ✅ 60 s is a firm limit for every default test. An agent whose test can't fit stops and asks (rejected: a longer limit for named suites).
- ✅ Vango will stop only programs it built, so the tests that run FFmpeg stay in the default suite unchanged (rejected: running them nightly; a per-test opt-out).
- ✅ Ignored tests run under stock `cargo test -- --ignored` (rejected: keeping nextest for them; separate programs).

Strict Vango stops a test that sleeps, or whose timed wait expires. A wait that an event ends in time passes. It runs a target's tests in shared processes, gives them loopback only, and lets them write only to their own temporary directory. On 2026-12-22, 472 of 16459 tests failed on Linux and 362 of 16140 on macOS:

| Cause | Linux | macOS |
| --- | --- | --- |
| Waits on real time | 396 | 299 |
| Needs its own process | 41 | 58 |
| Writes outside its scratch directory | 27 | 0 |

The other failures have causes of their own. Counts in the children come from a run of 24 crates on aarch64 Linux the same day, where 482 tests failed.

Rules every child keeps:

- A test that sleeps or waits out a real timer is a slow test to fix, never a candidate for an exemption, a retry or a longer limit.
- Keep real sockets where they are the point. Install a `kio::clock::Manual` clock so no timer expires on its own, await the event, and advance the clock only to fire a timer the test is about. Where the network's timing is the point, use the QUIC simulator (`moq_tokio::quic::driver::sim`).
- A frozen clock also stops QUIC pacing, so data past the first burst never leaves. On real sockets, select no congestion control on both ends, as `uring_workers_bound_stalled_handshakes` does in `rs/moq-relay/tests/integration/runtime_uring.rs`. A test that needs a real controller belongs on the simulator.
- Replace "sleep, then check nothing happened" with an event that proves the work was processed, then the check.
- Remove a file's `kio::clock::host_time()` calls as its tests stop needing them. They are a ready list of the tests on real time. `rs/AGENTS.md` still tells real-socket tests to call it and assert lower bounds, so the first child to land replaces that rule with these.
- Write files under `tempfile::tempdir()`, never `/tmp` or the checkout.
- Keep what each test proves: break the code it covers and see it fail.
- Finish with `vango test -p <crate>` clean on Linux and macOS, except the seven FFmpeg tests below, and the crate's nextest run still clean.

Seven tests need no rewrite: the six in `rs/moq-srt` that run FFmpeg's libsrt (`dial::libsrt::*`, `server::test::accept_libsrt*`) and `rs/moq-webrtc`'s `ffmpeg_publishes_over_whip`. FFmpeg waits on its own timers, so they fail under Vango until kixel-ai/rust2 [lets programs it didn't build wait](https://github.com/kixel-ai/rust2/tree/main/quest/m1/vango/strict-tests).

Public API: none. Wire: none.

## Related

- [Quarantined tests hold up under load](/quest/0.22.x/test-flakes-6/README.md) - keeps the same rules for flaky tests
- [Prune and consolidate redundant unit tests](/quest/0.22.0/prune-tests/README.md) - may delete a test before it needs rewriting
