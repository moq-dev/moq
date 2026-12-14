# [XS] @moq/net: downgrade routine subscriber Cancel resets from warn to debug

## Goal

Downgrade routine local and remote subscriber `Cancel` resets and session
teardown errors in `@moq/net`'s publisher (`#serveSubscribe` and `runProbe`)
from `console.warn` to `console.debug`, matching Rust `moq-net`'s `is_cancel`,
so normal unsubscribes and disconnects stop spamming browser logs.

Non-goals: changing wire error codes or downgrading non-cancel publish errors.

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10796](https://github.com/moq-dev/moq/issues/10796)): ✅ plan a
focused log-level parity fix in `js/net`.

Guidance:

- Root cause verified in `js/net/src/lite/publisher.ts:1301,1619-1621`:
  `#serveSubscribe` compares `if (e === cancel)` against the local sentinel
  instance instead of checking the error kind/code. Once `#runTrack` starts, a
  peer's `STOP_SENDING(Cancel)` or `RESET_STREAM(Cancel)` surfaces as a fresh
  `StreamError(StreamCode.Cancel)` from `fromTransport()`, falling into
  `console.warn("publish error: ... error=remote error: 1")`.
- Classify with an `isCancel(e)` helper mirroring every arm of Rust's
  `is_cancel` (`rs/moq-net/src/lite/publisher.rs:1571-1577`:
  `StreamError::Cancel | SessionError::Cancel | Error::Transport(_) |
  Error::IdleTimeout`), mapped to JS error types in `js/net/src/error.ts`:
  - `StreamError` with `code === StreamCode.Cancel` or
    `code === StreamCode.SessionClosed`
  - `SessionError` with `code === SessionCode.Cancel`
  - Transport/session-drop errors (e.g. `err.source === "session"`, matching
    `localStreamCode` at `js/net/src/error.ts:406-407`, and transport/idle
    teardown errors without a MoQ error code)
  Log those at `console.debug` in `#serveSubscribe` and `runProbe`
  (`publisher.ts:3432`).
- Add unit tests verifying that a remote `StreamCode.Cancel` reset and a
  transport/session teardown do not emit `console.warn`, while genuine publish
  errors still warn.

Public API: none. Wire: none.

## Closes

- [#10796](https://github.com/moq-dev/moq/issues/10796)
