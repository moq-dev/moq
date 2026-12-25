# [M] Lazy-load @moq/net lite media-serving publisher code on demand

## Goal

A `@moq/net` lite watch-only session (including default `<moq-watch>` / `new Moq.Connection({ enabled })` sessions where `js/net/src/connection/pool.ts` passes an empty `publish: origin.consume()`) loads the media-serving publishing code only on demand (matching `js/net/src/connection/handshake.ts`'s dynamic import of `ietf/connection.ts`), while still answering announcements, probes, grant enforcement, auth checks, protocol-violation checks, and close draining immediately, with before/after bundle sizes measured via `sh/size/bundles.ts`. Non-goals: removing `pako` (already audited and kept in [moq-dev/moq#8719](https://github.com/moq-dev/moq/pull/8719) until native compression satisfies the frame contract), splitting `resume`/`window`/`track`, or changing `@moq/net`'s public API or wire behavior.

## Plan

Context: [moq-dev/moq#13827](https://github.com/moq-dev/moq/pull/13827) (merged on `main`) keeps `js/net` hand-written, removing the prior reason [moq-dev/moq#12859](https://github.com/moq-dev/moq/pull/12859) declined splitting the lite publisher out of consumer initial chunks.

### 1. Split the lightweight control/refusal shell from media-serving publishing (`js/net/src/lite/`)

A literal "import `Publisher` only when `publish` is provided" fails in two ways: `js/net/src/lite/connection.ts` (`lines 47, 329, 427, 446, 482, 606-653, 751-754`) unconditionally relies on `this.#publisher` for control paths that remain live without a `publish` origin, and default watch sessions (`<moq-watch>` at `js/watch/src/element.ts:319` -> `js/net/src/connection/pool.ts:356,671`) always pass an empty `publish: origin.consume()` origin.

- **Keep lightweight control/refusal paths in the static shell**:
  - Lite-07 `ANNOUNCE_REQUEST` handling (`continuing()`, `request()` via `js/net/src/lite/answer.ts`) and pre-lite-07 `runAnnounce` (answering an empty origin and withdrawing cleanly on close);
  - `runProbe` (reporting transport stats on peer `PROBE` streams);
  - `runEnforce` (delegating to `enforceGrant` from `js/net/src/auth_session.ts`, which `connection.ts` already imports, so lite-07 clients never load the publisher chunk just to start grant enforcement);
  - `close()` / `drain()` (`Withdrawal`, lite-07 `AnnounceStream.finish()`, and `owe(...)` tracking) and `abort()` / `close()`;
  - Auth-checked stream refusals (`Gate` / `unauthorized` vs `Unroutable` matching `js/net/src/lite/publisher.ts:1369`, plus subscription ID claiming and trailing-data protocol-violation checks) for incoming `SUBSCRIBE`, `DATAGRAMS`, `FETCH`, `TRACK`, and `TRACKS` streams when `publish` is absent or cannot resolve the broadcast.
- **Lazy-load media serving on demand**:
  - Move the heavy media-serving publishing implementation in `js/net/src/lite/publisher.ts` (subscription serving, group/frame streaming, fetch serving, datagram tracks, track info/listing) behind a dynamic `import("./publisher.ts")`, following `js/net/src/connection/handshake.ts:96`'s `import("../ietf/connection.ts")` pattern.
  - Never trigger the dynamic import when `publish` is omitted or remains idle/empty (the default `<moq-watch>` / `Connection` path): answer announcements, probes, `runEnforce`, stream refusals, and close drains directly from the lightweight shell.
  - Trigger the dynamic import only on the first local broadcast advertisement in `publish` or on the first incoming serving request (`SUBSCRIBE`, `DATAGRAMS`, `FETCH`, `TRACK`, `TRACKS`) that resolves to a broadcast in `publish`, awaiting its promise before dispatching serving handlers so early incoming requests never race or drop while the chunk loads, and ensuring `drain()` waits for any in-flight load and owed request.

### 2. Measure savings and verify

- **Bundle measurement**: because the lightweight control/refusal/announce/probe shell remains in the initial chunk, the full `lite/publisher.ts` size (~58.7 KB raw / ~15.7 KB Brotli) is an upper bound. Run `sh/size/bundles.ts` before and after to record actual initial-chunk raw, gzip, and Brotli sizes across `net`, `hang`, `watch`, `watch-ui`, and `publish`, and verify via the generated esbuild metafiles that the media-serving publisher module is absent from the static initial chunk and emitted only as a dynamic chunk.
- **Tests**: cover watch-only sessions (both with `publish` omitted and with a default `<moq-watch>` / `Connection` empty `publish: origin.consume()`), verifying the dynamic publisher chunk is never requested while answering lite-07 and pre-lite-07 announces, `PROBE`, `runEnforce`, auth-denied vs `Unroutable` stream refusals, protocol violations, and `close()` draining, plus publishing sessions serving broadcasts across the dynamic import boundary in `js/net/src/lite/connection.test.ts`.
- **Checks**: run `just check` (JS build, typecheck, and tests).

Public API: none. Wire: none.

## Closes

- [#13836](https://github.com/moq-dev/moq/issues/13836)

## Related

- [Adopt native browser codecs when the frame contract holds](/quest/parked/native-compression-adopt.md) - tracks native replacement for bundled `pako` compression
- [Audit build and CI cost](/quest/0.24/audit-cost.md) - tracks `@moq/net` bundle size history
