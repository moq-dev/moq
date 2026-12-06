# [XS] @moq/net: downgrade routine subscriber Cancel resets from warn to debug

## Goal

Downgrade routine local and remote subscriber `Cancel` resets in `@moq/net`'s
publisher (`#serveSubscribe` and `runProbe`) from `console.warn` to
`console.debug`, matching Rust `moq-net`, so normal unsubscribes stop spamming
browser logs.

Non-goals: changing wire error codes or downgrading non-cancel publish errors.

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10796](https://github.com/moq-dev/moq/issues/10796)): ✅ plan a
focused log-level parity fix in `js/net`.

Guidance:

- Root cause verified in `js/net/src/lite/publisher.ts:1301,1619-1621`:
  `#serveSubscribe` compares `if (e === cancel)` against the local sentinel
  instance instead of checking the error code. Once `#runTrack` starts, a
  peer's `STOP_SENDING(Cancel)` or `RESET_STREAM(Cancel)` surfaces as a fresh
  `StreamError(StreamCode.Cancel)` from `fromTransport()`, falling into
  `console.warn("publish error: ... error=remote error: 1")`.
- Classify with a helper mirroring Rust's `is_cancel`
  (`rs/moq-net/src/lite/publisher.rs:1569-1578`): treat `StreamCode.Cancel`
  (local or remote), `SessionCode.Cancel`, and normal session close as
  `console.debug` in `#serveSubscribe` and `runProbe` (`publisher.ts:3432`).
- Add a unit test verifying that a remote subscriber cancel does not emit a
  `console.warn`.

Public API: none. Wire: none.

## Closes

- [#10796](https://github.com/moq-dev/moq/issues/10796)
