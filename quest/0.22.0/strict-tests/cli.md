# [M] CLI tests stop waiting on real time

## Goal

Every `rs/moq-cli`, `rs/moq-auth`, `rs/moq-crypto` and `rs/moq-bench` test passes under strict `vango test`. On 2026-12-22, 23 of `moq-cli`'s 305 tests failed on Linux, and four in the others.

## Plan

Follow the [epic's rules](/quest/0.22.0/strict-tests/README.md).

- **`moq-cli` integration** (16 failures, `src/integration/`): `identities` (4), `adapt` and `report` (3 each), `files` and `import` (2 each), `listen`, `rtsp`. The commands run on the host clock, so their reconnect, report and pacing timers expire. Run the command's own entry point in process on a `Manual` clock and await its output. Keep a spawned `moq` only where the process is the point, such as exit codes and signals, and end it by an event before any timer is due. `an_export_stage_ending_during_drain_waits_for_every_session` covers both a signal and the drain deadline after it, so check the deadline in process on the clock and the signal in a child.
- **`moq-cli` commands** (7): `announced` (3), `fetch` (2), `publish`, `subscribe` tests, with the same clock.
- **`moq-auth`**: `client::tests::a_nudge_during_inflight…` waits out a refresh. On macOS `serve/test.rs` compares Vango's virtual time with `kio::clock::wall()`, so take both sides from one clock.
- **`moq-crypto`**: `tls::test::rotating_the_files…` sleeps in 10 ms steps until the file watcher (`src/tls/watch.rs`) reloads. Keep the real watcher and await its reload, since no timer drives it.
- **`moq-bench`**: `tests/host.rs` samples a process for 10 ms, and `host::linux::test::denied_fd_table…` reads its own `/proc` entries, which the sandbox denies. Sample on a manual clock, from a `/proc` fixture in the scratch directory.

Public API: none. Wire: none.
