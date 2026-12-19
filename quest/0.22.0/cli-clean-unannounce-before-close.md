# [S] Flush clean publisher broadcast unannounce before QUIC session close

## Goal

Ensure clean publisher teardown (`moq-cli` EOF linger -> `run_stages` -> `detach` / `connecting.close()`) flushes broadcast `End` unannounce delivery before QUIC session withdrawal reaches relay observers, verified by a deterministic ordering regression test while preserving `Offline` for genuinely interrupted sessions.

## Plan

Imported 2026-12-18 from [#12468](https://github.com/moq-dev/moq/issues/12468).

Context: when `moq-cli` finishes a broadcast cleanly (`rs/moq-cli/src/publish.rs` `end()` -> `moq_mux::Linger`, then `rs/moq-cli/src/main.rs` `run_stages()` -> `detach(connection, client, &cluster)` calling `connecting.close().await`), dropping the broadcast and closing the attached QUIC session can race under load: the relay observes QUIC session withdrawal before the broadcast `End` route event on the announce stream, misclassifying a clean exit as `Offline`.

Steps:

- Trace the unannounce flush and session-close ordering across `rs/moq-cli/src/publish.rs`, `rs/moq-cli/src/main.rs` (`detach`), and `moq-tokio` / `moq-net` session teardown to see where the `End` unannounce is dropped or overtaken by connection close.
- Ensure the clean teardown path flushes pending broadcast `End` unannounce delivery (bounded so a stalled peer cannot hang exit) before sending QUIC connection close, without weakening `Offline` reporting for abrupt disconnects or transport errors.
- Add a deterministic regression test controlling stream-vs-close delivery order (no host-clock sleeps) that reproduces the `Offline` misclassification on `main` and verifies clean exit delivers `End` before session withdrawal while an interrupted session remains `Offline`.

Public API: none. Wire: none.

## Closes

- [#12468](https://github.com/moq-dev/moq/issues/12468)
