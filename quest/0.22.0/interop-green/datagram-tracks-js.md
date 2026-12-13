# [S] Fix host-load timeout in datagram_tracks_javascript

## Goal

`datagram_tracks_javascript` (`just test js-peers`, in Interop) passes reliably under CPU contention without timing out or asserting delivery across the 20 ms in-memory datagram `MAX_AGE` window, without weakening production datagram `MAX_AGE` bounds or raising test timeouts.

## Plan

Auto-planned 2026-12-07 from [moq-dev/moq#11119](https://github.com/moq-dev/moq/issues/11119) under the [questline](/quest/README.md) test-flake policy. Placed in [interop green](/quest/0.22.0/interop-green/README.md) because `datagram_tracks_javascript` (`rs/moq-tokio/tests/integration/datagram_tracks.rs:244-246`) runs in `.github/workflows/interop.yml` (`just test js-peers`, signal-only Interop, observed twice locally on PR [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990)).

Verified root-cause lead (the issue's UDP hypothesis is wrong: `datagram_tracks.rs:3-4` and `test/datagram-tracks/client.ts:2-3` run over reliable WebSocket QMux, not UDP):
- Both `js/net/src/datagram.ts:49,72-74,98` and `rs/moq-net/src/model/datagram.rs:70,122-124,216,249` enforce a hard 20 ms `MAX_AGE` on the in-memory datagram track buffer.
- `test/datagram-tracks/client.ts:92-99` writes all 3 `AUDIO` and 2 `EVENTS` datagrams synchronously in one burst and then blocks on `await expectLine("finish")`.
- `rs/moq-tokio/tests/integration/datagram_tracks.rs:135-160` reads all 3 `AUDIO` datagrams first and only starts polling `events.recv()` afterward, then writes `"finish\n"` to JS stdin.
- Under CPU contention, any >20 ms delay either between JS `write()` and WebSocket flush or between Rust receiving `events` into its datagram buffer and finishing the `audio` loop expires a datagram on `MAX_AGE`, deadlocking both sides until the 15 s timeout. Also check `client.ts:91`'s priority-wait handshake when reproducing.

Steps:
- Reproduce by pinning the test processes to one core with `taskset` or injecting a >20 ms scheduling delay between burst write and `events.recv()` (never load the shared host CPU).
- Fix the test harness/coordination (for example reading `audio` and `events` concurrently and/or pacing/synchronizing writes with receipt rather than asserting exact delivery of a burst sitting across a 20 ms wall-clock expiry window), and verify `just test js-peers` passes reliably under single-core pinning.

Public API: none. Wire: none.

## Closes

- [#11119](https://github.com/moq-dev/moq/issues/11119)
