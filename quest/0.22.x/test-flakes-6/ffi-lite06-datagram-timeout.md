# [S] Stabilize lite-06 datagram receive tests in moq-ffi

## Goal

Both `moq-ffi` `test::datagrams_cross_lite06` and `test::requested_datagrams_cross_lite06` reliably receive their single datagram over real `moq-lite-06` negotiation without resending or raising timeouts.

## Plan

Imported 2026-12-15 combining [#12012](https://github.com/moq-dev/moq/issues/12012) and [#12039](https://github.com/moq-dev/moq/issues/12039), which share the `datagram_connection` fixture in `rs/moq-ffi/src/test.rs` and the `moq-lite-06` datagram bridge. Both timed out at `consumer.recv()` after ~10.2 s on merge-queue runs ([PR #11889 run](https://github.com/moq-dev/moq/actions/runs/49497022022/job/152377522409) for `datagrams_cross_lite06`; [main queue run](https://github.com/moq-dev/moq/actions/runs/49238501616/job/151479061313) for `requested_datagrams_cross_lite06`) despite passing in ~20 ms when uncontended.

- Trace both the direct (`create_datagrams`) and dynamically requested (`requests().datagrams()` -> `request.accept(None)`) lite-06 paths across `datagram_connection` in `rs/moq-ffi/src/test.rs` and `moq-net`'s `Legacy` / `HeldDatagrams` bridge: request acceptance, subscription readiness, send, 20 ms expiry, and receive.
- Inject a controlled delay at the observed gap to reproduce the missed single datagram on both paths before fixing.
- Fix any subscription/send ordering race in the lite-06 bridge or control the fixture clock where the 20 ms expiry is incidental, preserving production expiry semantics.
- Verify `datagrams_cross_lite06`, `requested_datagrams_cross_lite06`, `requested_datagrams_cross_a_default_connection`, and `requested_datagrams_cross_lite07` while keeping single-write assertions, real protocol negotiation, payload/timestamp assertions, existing `TIMEOUT`, and the unanswered stream handler.

Public API: none. Wire: none.

## Closes

- [#12012](https://github.com/moq-dev/moq/issues/12012)
- [#12039](https://github.com/moq-dev/moq/issues/12039)
