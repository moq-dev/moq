# [S] Fix js/net stream/close leaks and bound @moq/hang #unjoined gaps

## Goal

Eliminate `js/net` stream lock leaks, untracked bidi teardown, clean-close masking on fatal errors, and 0-byte chunk crashes, and bound `@moq/hang` `Consumer.#unjoined` against unbounded skip/drop floods before the first group arrives.

## Plan

Verified state on `main`:
- `js/net/src/stream.ts:204-212`: `Stream.accept()` calls `reader.releaseLock()` after `await reader.read()` without `try/finally`, leaking the lock on `quic.incomingBidirectionalStreams` if `read()` rejects.
- `js/net/src/stream.ts:324-326`: `Reader.#fill()` throws raw `Error("unexpected empty chunk")` if a WebTransport or QMux stream yields a 0-byte `Uint8Array` chunk instead of skipping it and reading again.
- `js/net/src/lite/connection.ts:451-458,507`: `#closeTransport()` calls `this.#quic.close()` with no `closeCode`/`reason` on non-`ProtocolViolation` fatal errors, sending code `0` (clean `Cancel`) to the peer instead of `SessionCode.Internal`.
- `js/net/src/lite/connection.ts:573-590`: `#runBidis()` spawns `#runBidi(stream)` fire-and-forget without tracking in-flight bidi promises for teardown cleanup (unlike `#unis` at `:153,512`).
- `js/hang/src/container/consumer.ts:313,564`: `#backlog()` pushes `{ end, landed }` onto `this.#unjoined` without bound whenever `this.#active === undefined`, letting continuous `SUBSCRIBE_DROP`/`SUBSCRIBE_SKIP`/`SUBSCRIBE_OLD` notices before the first playable group grow memory indefinitely.

Implementation:
- Wrap `reader.releaseLock()` in `try/finally` in `Stream.accept()` (`js/net/src/stream.ts:209`), and loop past 0-byte chunks in `Reader.#fill()` (`js/net/src/stream.ts:324`).
- In `js/net/src/lite/connection.ts`:
  - Pass `closeCode` and a bounded reason (e.g. `SessionCode.Internal` for unexpected fatal errors, preserving explicit `SessionError` codes) to `#closeTransport()` instead of empty `this.#quic.close()`.
  - Track in-flight `#runBidi` promises in a `#bidis` set and await/drain them in `#run()`'s `finally` alongside `#unis`.
- In `js/hang/src/container/consumer.ts`: coalesce/bound `#unjoined` pre-join gap entries (retaining only the non-dominated watermark/bounded history needed once `#joined` settles) so unbounded skip/drop streams cannot exhaust memory.
- Merge note: open PR [moq-dev/moq#13741](https://github.com/moq-dev/moq/pull/13741) also edits `js/hang/src/container/consumer.ts`.

Verification:
- Deterministic unit tests in `js/net/src/` and `js/hang/src/container/`:
  - Throwing `incomingBidirectionalStreams.read()` still releases its reader lock.
  - A 0-byte chunk from a transport `ReadableStream` is skipped transparently.
  - Non-violation fatal errors close the transport with `SessionCode.Internal` (not `0`), and teardown awaits in-flight bidi handlers.
  - Emitting thousands of pre-join skip/drop events on `@moq/hang` `Consumer` keeps `#unjoined` bounded while preserving backlog latency behavior when the first group lands.
- Run `quest gate just js check` and `quest gate just js test`.

Public API: none. Wire: none.

## Related

- [Shed per-session live edges in js/net and detach small slices in Reader](/quest/0.22.0/js-net-cache-byte-budget-and-slice-copy.md) - also edits `js/net/src/stream.ts`
