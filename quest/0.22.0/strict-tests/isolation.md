# [M] Tests share a process and write only to scratch

## Goal

Every `rs/moq-ffi`, `rs/libmoq`, `rs/kuic`, `rs/moq-mux` and `rs/xtask` test passes under strict `vango test`. On 2026-12-22, 86 failed on Linux: 32 assert they run under nextest, 18 write in the build directory, and most others wait on real time. Tests that need a process to themselves also pass under stock `cargo test`.

## Plan

Follow the [epic's rules](/quest/0.22.0/strict-tests/README.md).

- **Own process**: nextest gives each test a process, while Vango and `cargo test` share one. Prefer passing the state in. Where a process-wide choice is what the test covers, rerun it in a child. `test_env::Env::isolate()` does that only when a variable differs from the current environment, so add a form to `rs/test-env` that always starts the child.
- **`moq-ffi`** (39, `src/test.rs`) and **`libmoq`** (13, `src/test.rs`): the runtime picks its clock once per process (`start_host_clock` and `start_test_clock` in `src/ffi.rs`), so tests that want different ones collide. Tests already default to the manual clock, but it belongs to the shared runtime: advancing it fires every test's timers, and `moq_ffi_shutdown` stops them all. Some also assert that they started the runtime, such as `datagram_demand_is_independent_and_aggregates_priority`. Let only tests that do none of these share a process, and isolate the rest. The other 20 wait on real sessions, so await the event. `test::rung` sends through a shaped uplink in real time and has its own two-minute nextest limit: shape it on the manual clock so it needs neither.
- **`kuic`** (14): `builders_need_tls13` in `src/tests/provider.rs` installs a provider without TLS 1.3 for the whole process, which breaks later tests in the batch. Isolating that one test should fix the rest.
- **`moq-mux`** (18): `src/container/ts/recovery_test.rs` caches FFmpeg output beside the test binary. Write it to the scratch directory and share it within the process, and measure the cost of regenerating it. If it is slow, commit small fixtures instead.
- **`xtask`** (2): `src/ports/test.rs` reads `/proc` for a live process. Pass the process lookup in.

Public API: none. Wire: none.
