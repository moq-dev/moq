# [M] Drop WebSocketStream and drive @moq/qmux directly over WebSocket

## Goal

Eliminate Chromium renderer crashes on TCP resets under write backpressure and remove the `WebSocketStream` abstraction from `@moq/qmux` by driving `Session` directly over plain `WebSocket` / `WebSocketLike`.

Specifically:
- Delete `js/qmux/src/web-socket-stream.ts` (the 475-line `WebSocketStream` ponyfill + `openWebSocketStream` wrapper) and its test file, and drop `WebSocketStreamLike`, `WebSocketStreamOpenEvent`, `WebSocketStreamCloseEvent`, `WebSocketStreamCloseInfo`, and `WebSocketStreamData` from `@moq/qmux`'s public API.
- Drive `Session` (both client dialing and `Session.accept(...)`) directly over `WebSocket` / `WebSocketLike` without wrapping in `ReadableStream` / `WritableStream` or preferring `globalThis.WebSocketStream`, including avoiding hidden-tab `setTimeout` throttling stalls under backpressure.
- Measure and tune the `bufferedAmount` send-buffer high-water mark (`DEFAULT_SEND_BUFFER_SIZE`, currently `64 * 1024` with a 10 ms poll) via `js/qmux/bench/upload.ts` and `js/qmux/bench/send.ts`, balancing large-frame latency (e.g. 300 KB frames) against bytes committed to the OS send buffer that `SendScheduler` can no longer reprioritize.
- Update all in-tree adapters, tests, benchmarks, and docs (`test/qmux/bun-socket.ts`, `js/qmux/src/session.test.ts`, `js/net/src/connection/connect.test.ts`, `js/net/src/connection/reload.test.ts`, `js/net/bench/qmux.ts`, `js/qmux/bench/*`, `test/smoke/clients/js/driver.ts`, `js/qmux/README.md`, `js/qmux/api/index.api.md`), recording the breaking migration note in the implementation PR's `## Impact` section rather than editing published `js/qmux/MIGRATE.md` sections.
- Update `test/interop/clients/js/qmux-datagrams.browser.ts` and `test/interop/clients/js/qmux-datagrams/main.ts` to test over plain `WebSocket`, add a real-Chromium regression test that stalls the server (`socket.pause()`), resets the TCP socket while writes are queued under backpressure, and asserts the page survives with no `crash` event and `session.closed` rejects cleanly, and verify backpressure drain on a hidden Chromium tab.

Non-goals: wire format changes; loosening `WebSocketLike` event-handler signatures to drop bare DOM `WebSocket` from `.d.ts` (tracked in [Remove DOM-only globals from @moq/net and @moq/qmux .d.ts and declare npm engines](/quest/0.23/js-net-dom-free-dts-and-engines.md)); editing published sections of `js/qmux/MIGRATE.md` (gathered at release cut per `RELEASE.md:19` and enforced by `sh/migrate.sh`); or dropping `globalThis.WebSocketStream = dead` from `test/smoke/clients/js/driver.ts` before a release without `WebSocketStream` publishes to npm.

## Plan

Imported 2026-12-27 from [#14676](https://github.com/moq-dev/moq/issues/14676).

Decided 2026-12-27 (maintainer, [#14676](https://github.com/moq-dev/moq/issues/14676)): ✅ plan `[M]` at `quest/0.22.0/qmux-drop-websocket-stream.md` (prioritized in `0.22.0` ahead of `0.23` on `phase = "breaking"` `main`, targeting `main` only rather than a direct `release` port) to delete native `WebSocketStream` usage and the `WebSocketStream` ponyfill (`js/qmux/src/web-socket-stream.ts`) from `@moq/qmux`, drop the `WebSocketStream*` public types, and drive `Session` directly over plain `WebSocket` / `WebSocketLike` with measured `bufferedAmount` send-buffer tuning and a real-Chromium backpressure-reset regression test (rejected: defaulting Chromium to the ponyfill while keeping `web-socket-stream.ts`; keeping native `WebSocketStream` as default with an opt-out option; keeping `WebSocketStreamLike` on `Session.accept()`).

### Verified reproduction

Confirmed locally against Chromium `156.0.8078.4` via Playwright:
- A raw TCP WebSocket server accepts the upgrade, pauses reading (`socket.pause()`) so kernel TCP backpressure stalls browser writes, then resets the TCP socket (`socket.resetAndDestroy()`) after 400 ms.
- Native `WebSocketStream` awaiting `writer.write(new Uint8Array(64 * 1024))` in a loop triggers an immediate Chromium renderer crash (`page.on("crash")` fires, `evaluate` throws `Target crashed`, page dead, so JS reconnect logic can never run).
- Plain `WebSocket` control with `ws.send(64 KiB)` (~4.65 MB queued in `bufferedAmount`) cleanly fires `onclose` with code `1006` and keeps the page alive (`crashed: false, alive: true`).
- Checked `issues.chromium.org`: no existing Chromium bug matched this renderer crash.

### Verified locations on `origin/main`

- `js/qmux/src/web-socket-stream.ts` (475 lines): `WebSocketStream` ponyfill (`drain` 10 ms `sleep` poll at lines 224-237, `WebSocketLike` / `Socket` at lines 92-134, `websocketErrorDetail` / `sanitizeWebSocketDetail` at lines 154-210, `sendable` `SharedArrayBuffer` copy at lines 245-249, `openWebSocketStream` preferring `globalThis.WebSocketStream` at lines 458-475).
- `js/qmux/src/web-socket-stream.test.ts` (585 lines, also listed in `js/common/no-double-cast.allow:59`): tests for error detail / URL redaction, `SharedArrayBuffer` copies, `bufferedAmount` drain and live `setHighWaterMark`, adopted socket `readyState` handling (`CONNECTING`/`OPEN`/`CLOSING`/`CLOSED`), and compile-time `WebSocket` assignability.
- `js/qmux/src/session.ts`:
  - `DEFAULT_SEND_BUFFER_SIZE = 64 * 1024` (`lines 554-557`), `toWebSocketStream` (`lines 564-566`).
  - `Session` constructor (`lines 863-925`) and `Session.accept` (`lines 950-957`) accepting `WebSocketStreamLike`, dialing via `openWebSocketStream`.
  - `#attach` (`lines 960-1007`) branching between `WritableStreamSink` (ponyfill) and `BacklogSink` (native `WebSocketStream` / external `WebSocketStreamLike`), plus `#readLoop` (`lines 1009-1034`) and `setSendBufferSize` (`lines 2117-2121`).
- `js/qmux/src/scheduler.ts:46-143` and `js/qmux/src/scheduler.test.ts:414,433-508`: `WritableStreamSink` and `BacklogSink` (both exist solely to wrap `WebSocketStream` writables).
- `js/qmux/src/index.ts:18-25` and `js/qmux/api/index.api.md:63-64,134-159`: exported `WebSocketStream*` types and `Session` signatures.
- `version.json:2-7`: `phase = "breaking"`, `@moq/qmux` listed under `exemptions.npm` (off the shared minor per `RELEASE.md:45`, so its own minor bumps independently of MoQ's shared cut).
- `test/qmux/bun-socket.ts:1-68`, `test/qmux/interop.test.ts:6,223-242`: `BunSocketStream implements WebSocketStreamLike`.
- `js/qmux/src/session.test.ts`: `FakePeer` stubs `globalThis.WebSocketStream` (`lines 32-164`, `338-350`, `948`, `1244-1248`, `1328`, `1500-1508`, `2198`, `3146-3286`, `3448-3450`).
- `js/qmux/bench/upload.ts:9`, `js/qmux/bench/send.ts:8-37`, `js/qmux/bench/datagrams.ts:4-33`: import from `../src/web-socket-stream.ts` (`send.ts` and `datagrams.ts` construct `WebSocketStreamLike` stubs).
- `js/net/src/connection/connect.ts:719`: comment referencing `WebSocketStream`.
- `js/net/src/connection/connect.test.ts:819-858,1353-1429,1491-1551`: `observeDial`, transport-race tests, `qmuxStreams`, and `webSocketPlan` stub `globalThis.WebSocketStream`.
- `js/net/src/connection/reload.test.ts:3,50,923-950`: `GLOBALS` includes `"WebSocketStream"` and `serveWebSocket` stubs `WebSocketStream` with `TransformStream` pairs.
- `js/net/bench/qmux.ts:4,11,48-78`: inline `WebSocketStreamLike` wrapper around `Bun.serve` `ws`.
- `test/interop/clients/js/qmux-datagrams.browser.ts:1-75` and `test/interop/clients/js/qmux-datagrams/main.ts:1-20` (wired in `test/justfile:30` and `test/interop/clients/js/tsconfig.json:9-10`): assert `typeof globalThis.WebSocketStream === "function"` and use `BunSocketStream`.
- `test/smoke/clients/js/driver.ts:84-91`: disables both `globalThis.WebSocket` and `globalThis.WebSocketStream` when `SMOKE_WEBSOCKET === "0"`.
- `js/qmux/README.md:64`: mentions passing a `WebSocketStream`.

### Design and implementation

1. **Delete `WebSocketStream` and narrow `@moq/qmux` public API**:
   - Delete `js/qmux/src/web-socket-stream.ts` and `js/qmux/src/web-socket-stream.test.ts`, and remove `js/qmux/src/web-socket-stream.test.ts` from `js/common/no-double-cast.allow:59`.
   - Keep `WebSocketLike` and `Socket` (`WebSocketLike | WebSocket`) plus the internal socket helpers (`websocketErrorDetail`, `sanitizeWebSocketDetail`, `sendable`, `websocketCloseError`) in a focused internal module (e.g. `js/qmux/src/socket.ts`) or directly alongside the direct socket sink.
   - Remove `WebSocketStreamLike`, `WebSocketStreamOpenEvent`, `WebSocketStreamCloseEvent`, `WebSocketStreamCloseInfo`, and `WebSocketStreamData` from `js/qmux/src/index.ts`.
   - Narrow `Session` constructor to `source: string | URL | WebSocket | WebSocketLike` and `Session.accept` to `socket: WebSocket | WebSocketLike`.

2. **Drive `Session` directly over `WebSocket` / `WebSocketLike` (`js/qmux/src/session.ts`, `js/qmux/src/scheduler.ts`)**:
   - Dial string/URL sources directly with `new globalThis.WebSocket(toWebSocketUrl(source), subprotocols)` (throwing a clear error if `globalThis.WebSocket` is absent), and attach adopted `WebSocket` / `WebSocketLike` instances directly without `ReadableStream` / `WritableStream` wrappers.
   - Set `ws.binaryType = "arraybuffer"` on both dialed and adopted sockets and wire `onopen`, `onmessage`, `onerror`, and `onclose` directly:
     - Handle all adopted `readyState` values: `CONNECTING (0)` waits for `onopen`; `OPEN (1)` starts asynchronously (or passes server role / `protocolOverride` explicitly before `#startSession` so `Session.accept` never races `#isServer`/`#protocolOverride`); `CLOSING (2)` waits for `onclose` so the peer's close code and reason survive; `CLOSED (3)` fails immediately (`WebSocket is already closed`) instead of hanging.
     - On `onmessage`: accept `ArrayBuffer` (wrap as `Uint8Array`) and `ArrayBufferView` (slice `new Uint8Array(view.buffer, view.byteOffset, view.byteLength)`) and pass directly to `#onData`; treat `string` text frames as `TransportCode.PROTOCOL_VIOLATION` closing the session.
     - On `onerror`: preserve `websocketErrorDetail` + `sanitizeWebSocketDetail` so underlying network errors/codes survive while URL queries/userinfo secrets are redacted to origin/`[redacted URL]` in both `error.message` and `error.cause`.
     - On `onclose`: settle abnormal drops with `code ?? 1006` and `reason ?? ""` if not already closed by a QMux close frame or `onerror`.
   - Replace `WritableStreamSink` and `BacklogSink` in `js/qmux/src/scheduler.ts` (updating `js/qmux/src/scheduler.test.ts` accordingly) with a single direct `WebSocketSink` implementing `SendSink` over `Socket`:
     - `write(bytes)` checks closed/errored state and `ws.readyState !== OPEN` (if `CLOSING`, waits for `onclose` instead of calling `ws.send()`, preserving the peer's close reason; if `ws.send()` throws synchronously, fails the sink cleanly), copies `SharedArrayBuffer`-backed views via `sendable(bytes)`, and calls `ws.send(...)`.
     - `wantsMore()` returns `!failed && ws.readyState === OPEN && ws.bufferedAmount <= highWaterMark`.
     - `ready()` returns immediately when `ws.bufferedAmount <= highWaterMark` (no microtask/timer on the hot path). When `ws.bufferedAmount > highWaterMark`, wait using `@moq/clock` `sleep` AND re-check `ws.bufferedAmount <= highWaterMark` immediately on non-timer wakeups: every inbound `onmessage`, every new `SendScheduler` enqueue, `setSendBufferSize` resize, and `onclose`/`onerror`. Because Chromium throttles main-thread `setTimeout` to ~1 s on hidden tabs, also ensure quiet-peer multi-record bursts (where no inbound message or new enqueue arrives while `bufferedAmount` drains) wake without hitting the 1 s throttle and without busy-spinning CPU on a genuinely stalled socket (e.g. an unthrottled wakeup mechanism verified against the throttled hidden-tab control in step 5).
     - `flush()` resolves once the `ws.send()` for accepted writes (including the final `APPLICATION_CLOSE` / `CONNECTION_CLOSE`) has executed (or rejects if the socket failed before sending), keeping `CLOSE_TIMEOUT` bounded teardown intact.
     - Wire `Session.setSendBufferSize(bytes)` directly to the `WebSocketSink`.

3. **Measure and tune `DEFAULT_SEND_BUFFER_SIZE` (`js/qmux/src/session.ts:557`)**:
   - Update `js/qmux/bench/upload.ts`, `js/qmux/bench/send.ts`, and `js/qmux/bench/datagrams.ts` to use `WebSocketLike` directly instead of `WebSocketStreamLike` / `../src/web-socket-stream.ts`.
   - Run `js/qmux/bench/upload.ts` (sweeping link rates 2-400 Mbps x buffer sizes, plus measuring 300 KB large-frame completion latency under backpressure) and `js/qmux/bench/send.ts` before and after the direct-WebSocket refactor.
   - Choose `DEFAULT_SEND_BUFFER_SIZE` (and the poll interval if measurement warrants adjusting it) from the measured trade-off between high-link throughput / 300 KB frame latency and slow-link urgent-frame reprioritization delay, documenting the measured numbers in the comment on `DEFAULT_SEND_BUFFER_SIZE` and in the implementation PR body.

4. **Update adapters, unit tests, benchmarks, smoke driver, and docs**:
   - `test/qmux/bun-socket.ts`: replace `BunSocketStream implements WebSocketStreamLike` with a `WebSocketLike` adapter (e.g. `BunSocket implements WebSocketLike`, exposing `bufferedAmount` via `getBufferedAmount()`, tracking `readyState`, and forwarding `open`/`message`/`close` to `onopen`/`onmessage`/`onclose`), and update `test/qmux/interop.test.ts` and `test/interop/clients/js/qmux-datagrams.browser.ts`.
   - `js/qmux/src/session.test.ts` (and a companion `js/qmux/src/socket.test.ts` if split): migrate `FakePeer` from stubbing `globalThis.WebSocketStream` to stubbing `globalThis.WebSocket` / `WebSocketLike`, update `accept()` and `Session.accept` tests, remove `ORIGINAL_WSS` / `WebSocketStream` stubs, and carry over all socket-level tests previously in `web-socket-stream.test.ts` (URL query/credential redaction, error detail extraction, `SharedArrayBuffer` copy, `bufferedAmount` drain + event-driven wakeup + live `setSendBufferSize` resize, `CONNECTING`/`OPEN`/`CLOSING`/`CLOSED` adoption, `CLOSING` write behavior, and the compile-time `WebSocket` -> `Session.accept` assignability check).
   - `js/net/src/connection/connect.ts:719`: update comment naming `WebSocketStream` to `WebSocket`.
   - `js/net/src/connection/connect.test.ts`: migrate `observeDial` (`lines 819-858`), the WebSocket-wins and same-turn race tests (`lines 1353-1429`), `qmuxStreams` (`lines 1491-1503`), and `webSocketPlan` (`lines 1510-1551`) from stubbing `globalThis.WebSocketStream` to stubbing `globalThis.WebSocket`.
   - `js/net/src/connection/reload.test.ts`: replace `"WebSocketStream"` in `GLOBALS` (`line 50`) with `"WebSocket"` and rewrite `serveWebSocket` (`lines 923-950`) to pair in-memory `WebSocketLike` sockets instead of `WebSocketStreamLike` / `TransformStream`.
   - `js/net/bench/qmux.ts`: replace the inline `WebSocketStreamLike` wrapper (`lines 4,11,48-78`) with a plain `WebSocketLike` adapter over `Bun.serve`'s `ws`.
   - `test/smoke/clients/js/driver.ts:84-91`: keep `globalThis.WebSocket = dead;` and add a comment on `globalThis.WebSocketStream = dead;` noting it remains only while previously published npm/jsdelivr `@moq/qmux` releases still prefer `WebSocketStream` (removing it early would let `SMOKE_WEBSOCKET=0` fall back on published releases before the next cut publishes).
   - `js/qmux/README.md:64` and `js/qmux/api/index.api.md`: remove `WebSocketStream` references from `README.md`, regenerate `js/qmux/api/index.api.md` via `just js fix`, and document the breaking removal and `WebSocketLike` migration in the implementation PR's `## Impact` section (do NOT edit published sections of `js/qmux/MIGRATE.md`; `sh/migrate.sh` rejects non-cut edits and the next breaking release cut gathers `## Impact` notes per `RELEASE.md:19`).

5. **Update browser test and add real-Chromium regression tests**:
   - Update `test/interop/clients/js/qmux-datagrams/main.ts` to drop the `typeof globalThis.WebSocketStream !== "function"` assertion and update comments to plain `WebSocket`.
   - Update `test/interop/clients/js/qmux-datagrams.browser.ts` to use the `WebSocketLike` adapter from `test/qmux/bun-socket.ts` and test datagrams over plain `WebSocket` in Chromium.
   - Add a real-Chromium backpressure-reset regression test (in `test/interop/clients/js/qmux-datagrams.browser.ts` or a sibling `*.browser.ts` wired into `test/justfile` and `test/interop/clients/js/tsconfig.json`):
     - Stand up a raw `node:net` TCP server that performs the RFC 6455 WebSocket upgrade handshake (`qmux-02` / `qmux-01`) and sends a QMux `TRANSPORT_PARAMETERS` record granting ample stream/connection credit so the browser `Session` becomes `ready` and can write continuously.
     - Pause server reads (`socket.pause()`) while the page loops writing 64 KiB chunks onto a unidirectional QMux stream so kernel TCP backpressure stalls browser writes.
     - Once writes are queued under backpressure, reset the TCP connection (`socket.resetAndDestroy()`).
     - Assert `page.on("crash")` does not fire, a post-reset `page.evaluate(() => true)` still succeeds (`alive`), and `session.closed` rejects cleanly with a `SessionError` (`WebTransportError` with `source === "session"`).
   - Add a real-Chromium hidden-tab backpressure test (separate from `test/interop/clients/js/harness.ts:126`, which launches Chromium with Playwright's default throttling-disabled switches):
     - Launch Chromium with `ignoreDefaultArgs: ["--disable-background-timer-throttling", "--disable-renderer-backgrounding", "--disable-backgrounding-occluded-windows"]`, put the publisher page into hidden state (accounting for Playwright focus emulation, e.g. opening a foreground second tab or using CDP page-visibility controls), and first assert the positive control: `document.visibilityState === "hidden"` and a control `setTimeout(..., 10)` chain in that page is actually throttled (well past 10 ms per tick).
     - Then push a quiet-peer write past `sendBufferSize` (such as a 300 KB frame followed by an urgent frame, with the server draining reads without sending unsolicited inbound messages) and assert drain and urgent-frame delivery complete well below Chromium's ~1 s background-timer throttle.

6. **Verification and `release` backport follow-up**:
   - Run `just js fast qmux`, `just js fast net`, `just test qmux`, the Chromium browser tests under `test/interop/clients/js` (`qmux-datagrams.browser.ts` and the new regression tests), `just test interop --all`, `just js fix`, and `just ci`.
   - **Release backport (`RELEASE.md:22`)**: this breaking refactor lands on `main` only (it cannot be ported as-is to `release`, where `just api-diff --deny` refuses breaking API changes). Once the `main` PR lands, suggest a separate API-compatible `release` backport PR to the maintainer (making `openWebSocketStream` on `release` always use the existing `WebSocketStream` ponyfill while keeping all exported `WebSocketStream*` types intact, plus the Chromium backpressure-reset regression test) in case a `@moq/qmux` `0.4.x` patch is wanted before the `0.23.0` cut ships.

Public API: breaking in `@moq/qmux` (removes `WebSocketStreamLike`, `WebSocketStreamOpenEvent`, `WebSocketStreamCloseEvent`, `WebSocketStreamCloseInfo`, and `WebSocketStreamData`; narrows `Session` constructor and `Session.accept` to `WebSocket | WebSocketLike`). `version.json` is in `phase = "breaking"` on `main` and lists `@moq/qmux` under `exemptions.npm` (off the shared minor, so `@moq/qmux` bumps its own minor independently at the cut rather than tying to MoQ's shared minor; it is still checked by `just api-diff --deny` on `release` backports). Mark the implementation PR title with `!` and put the migration note in its `## Impact` section. Wire: none.

## Related

- [Remove DOM-only globals from @moq/net and @moq/qmux .d.ts and declare npm engines](/quest/0.23/js-net-dom-free-dts-and-engines.md) - edits `WebSocketLike` and `Session` signatures (`WebSocketLike` moves out of the deleted `js/qmux/src/web-socket-stream.ts` and `WebSocketStreamLike` will already be gone)
- [Stream transports](/quest/0.24/stream-transports/README.md) - references `js/qmux/src/web-socket-stream.ts` in background notes

## Closes

- [#14676](https://github.com/moq-dev/moq/issues/14676)
