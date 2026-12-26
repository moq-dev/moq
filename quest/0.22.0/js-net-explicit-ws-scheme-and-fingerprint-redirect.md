# [S] Skip WebTransport race and probes for ws/wss URLs and reject redirects in JS fingerprint fetch

## Goal

Fix explicit `ws://` / `wss://` dialing and captive-portal dev fingerprint fetches in `@moq/net` so WebSocket-only deployments behind corporate firewalls connect without a 200ms penalty, a spurious 30s background backoff cap, or wasted periodic `Dials` token minting, matching `moq-tokio`'s scheme semantics.

Non-goals: changing WebTransport/WebSocket racing for `https://`, `http://`, `moql://`, or `moqt://` URLs, adding structured connection diagnostics (tracked in [js-net-connection-diagnostics](/quest/0.22.x/js-net-connection-diagnostics.md)), or changing `navigator.connection` handoff behavior (tracked in [js-net-network-handoff](/quest/0.22.x/js-net-network-handoff.md)).

## Plan

Verified state on `main`:
- **Explicit `ws://` / `wss://` URLs still race WebTransport (`js/net/src/connection/connect.ts:619,668-680,986`)**: `dialRace()` gates WebTransport only on `webTransportDialed(props.webtransport)` and never inspects `url.protocol`. Dialing `wss://relay.example.com/anon` or `ws://127.0.0.1:4443/anon` invokes `hedgeWebTransport()` -> `new WebTransport("wss://...")` (synchronously throwing `SyntaxError`), needlessly delays `connectWebSocket()` by `200ms` (`DEFAULT_WEBSOCKET_DELAY`), and records a spurious `websocketWon` entry.
- **Explicit `ws://` / `wss://` sessions probe WebTransport forever, burn `Dials` tokens, and use the 30s WebTransport backoff cap (`js/net/src/connection/reload.ts:1012-1046,1309`)**:
  - `Reload.#probe()` checks only `connection.transport !== "websocket" || !webTransportDialed(this.#dial.webtransport)`. On a live `ws://` or `wss://` connection, `#probe()` wakes up on its 10s–300s backoff indefinitely, calls `this.#credentials(dialing, ...)`, minting and discarding a fresh signed `Dials` token on every cycle, and calls `reachable()` -> `new WebTransport("wss://...")`, which always fails.
  - `Reload.#backoff()` (`reload.ts:1309`) also calls `webTransportDialed(this.#dial.webtransport)` to raise the hidden-tab retry cap from 5s to 30s (`BACKGROUND_BACKOFF_MAX`, which exists only to avoid Chromium's WebTransport handshake throttle), penalizing hidden `ws://`/`wss://` tabs that never dial WebTransport.
  - By contrast, `rs/moq-tokio/src/client.rs:143` treats `ws://`/`wss://` as WebSocket-only (zero head start, zero QUIC probing, and immediate `Missing::WebSocket` refusal if WebSocket is disabled).
- **Captive-portal redirects followed during `http://` fingerprint fetch (`js/net/src/connection/connect.ts:1004-1039`)**: `fetchFingerprint()` calls `fetch(url, { signal })` with default `redirect: "follow"`, unlike `rs/moq-tokio/src/quic/backend.rs:42` (`.redirect(Policy::none())`). Behind a captive portal on `http://` dev dials, `fetch` silently follows cross-origin portal redirects and throws a misleading `"fingerprint is longer than 64 hex characters"` error instead of refusing the redirect.

Implementation:
1. **Treat `ws:` / `wss:` as WebSocket-only (`js/net/src/connection/connect.ts`, `js/net/src/connection/reload.ts`, `js/net/src/connection/browser.ts`)**:
   - Add a scheme-aware helper (e.g., `webTransportDialedFor(url, options)`) that returns `false` when `url.protocol === "ws:" || url.protocol === "wss:"`.
   - Use it in `dialRace()`, `connectInner()` (`raced`), `reachable()`, `Reload.#probe()`, and `Reload.#backoff()` (using the active dial URL) so `ws:`/`wss:` dials start WebSocket immediately with `Duration.ZERO` head start, never instantiate `new WebTransport("ws(s)://...")`, never mutate `websocketWon`, never run periodic WebTransport probes or request `Dials` probe tokens, and keep the normal 5s hidden-tab retry ceiling.
   - Matching `rs/moq-tokio/src/client.rs:143` (`"ws" | "wss" => (!websocket).then_some(Missing::WebSocket)`), when `url.protocol` is `ws:`/`wss:` and `props.websocket?.enabled === false`, fail immediately with a clear error instead of trying WebTransport or silently overriding the caller's explicit opt-out.
2. **Refuse redirects in `fetchFingerprint()` (`js/net/src/connection/connect.ts:1004-1039`)**:
   - Pass `redirect: "manual"` (handling both `response.type === "opaqueredirect"` in browsers and `3xx` statuses in server/test runtimes) and fail immediately with a clear error naming the redirect/captive-portal status instead of downloading a portal HTML page.
3. **Verification**:
   - Add deterministic manual-clock unit tests in `js/net/src/connection/connect.test.ts` and `js/net/src/connection/reload.test.ts` proving `ws://` and `wss://` skip `new WebTransport`, dial WebSocket with 0ms delay, never run `#probe` or invoke `Dials` for probes, stay on the 5s hidden-tab backoff cap, and fail fast when `websocket.enabled === false`.
   - Add a unit test in `js/net/src/connection/connect.test.ts` verifying `fetchFingerprint()` refuses HTTP redirects instead of reading redirected bodies.
   - Run `just js check` and `just js test`.

Public API: none (bug fix aligning `ws://`/`wss://` and fingerprint redirect behavior with `moq-tokio`). Wire: none.

## Related

- [Expose structured connection state and bounded fault ring-buffer handle on js/net Connection](/quest/0.22.x/js-net-connection-diagnostics.md) - structured transport failure reporting in `@moq/net`
- [Handle Wi-Fi-to-cellular network handoff automatically in @moq/net](/quest/0.22.x/js-net-network-handoff.md) - browser network-change recovery
