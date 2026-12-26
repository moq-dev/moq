# [S] Preserve WebSocket failure details in @moq/qmux and fix JS runtime floor docs

## Goal

Preserve underlying WebSocket error details (`event.error`, `event.message`, close code, and close reason) in `@moq/qmux`'s `WebSocketStream` so Node, Bun, and Deno connection failures stop collapsing into opaque `"WebSocket connection error"` messages, and correct the documented minimum browser and Node versions in `doc/lib/js/index.md` to match the ES/Web APIs `@moq/*` unconditionally uses.

Non-goals: declaring `"engines"` in `js/*/package.json` or removing DOM-only global types from `@moq/net` / `@moq/qmux` `.d.ts` (both trigger `just api-diff --deny` under `phase = "additive"`, so both are tracked in [js-net-dom-free-dts-and-engines](/quest/0.23/js-net-dom-free-dts-and-engines.md)); or adding structured `Connection.diagnostics` (owned by [js-net-connection-diagnostics](/quest/0.22.x/js-net-connection-diagnostics.md)).

## Plan

Verified state on `main` (`0a97e9936f`):

1. **Swallowed WebSocket errors in `@moq/qmux`**:
   - `js/qmux/src/web-socket-stream.ts:294-297`:
     - `ws.onerror = () => finish(new Error("WebSocket connection error"), false);` ignores the event completely. In Node (`undici` WebSocket), Bun, and Deno, `ErrorEvent` exposes `event.error` (carrying `ECONNREFUSED`, `ENOTFOUND`, `DEPTH_ZERO_SELF_SIGNED_CERT`, `CERT_HAS_EXPIRED`, or non-101 HTTP status details) and `event.message`. Dropping them turns every server-side dial failure into `no transport connected: WebSocket connection error` in `js/net/src/connection/connect.ts:660`.
     - `ws.onclose = (event) => finish(new Error("WebSocket closed"), true, { closeCode: event.code ?? 1006, reason: event.reason ?? "" });` drops `event.code` and `event.reason` from the `Error` message, hiding server rejection reasons and abnormal closures when `opened` rejects or writes fail.
2. **Stale runtime floor claims in `doc/lib/js/index.md`**:
   - `doc/lib/js/index.md:54,64` states `Chrome, Edge 97+` and `Node 21+`.
   - `@moq/signals`, `@moq/qmux`, and `@moq/net` unconditionally call `Promise.withResolvers` (Node 22.0+, Chrome/Edge 119+, Firefox 121+, Safari 17.4+) and `AbortSignal.any` (Node 20.3+, Chrome/Edge 116+, Firefox 124+, Safari 17.4+), and Node 21 requires `--experimental-websocket` for `globalThis.WebSocket` (unflagged since Node 22.0).

Implementation steps:

1. **Preserve WebSocket error and close details in `js/qmux/src/web-socket-stream.ts`**:
   - Update `WebSocketLike` (`onerror` handler signature, if needed internally without changing public exports) and `ws.onerror` at lines 294-297 to read optional `(event as { error?: unknown; message?: string })`:
     - Extract a concise detail string from `event?.error` (including nested `.cause` / `.code` such as `ECONNREFUSED` or `DEPTH_ZERO_SELF_SIGNED_CERT` when present on Node `undici` errors) or `event?.message`.
     - Construct `new Error(detail ? \`WebSocket connection error: ${detail}\` : "WebSocket connection error", event?.error !== undefined ? { cause: event.error } : undefined)`, so browsers (which pass an opaque `Event`) keep the exact clean fallback message while Node, Bun, and Deno preserve the real failure and cause chain.
   - Update `ws.onclose` to format `code` and `reason` into the `Error` message when informative (e.g. `WebSocket closed (code ${code}: ${reason})` or `WebSocket closed (code ${code})`).
   - Audit `js/net/src/connection/connect.ts:655-663` so the aggregated `no transport connected: ...` error preserves this detail cleanly.
2. **Correct `doc/lib/js/index.md:52-64`**:
   - Update the browser support table (`Chrome, Edge 119+`, `Firefox 124+` with `153+` for WebTransport, `Safari 17.4+`) and server-side runtime note (`Node 22+`, `Bun`, `Deno`) to match the actual `Promise.withResolvers`, `AbortSignal.any`, and unflagged `WebSocket` baseline.
3. **Verify**:
   - Add unit tests in `js/qmux/src/web-socket-stream.test.ts` covering `onerror` with an `ErrorEvent` (`error` with `.cause`/`.code`, `message` only, and opaque browser `Event`), plus `onclose` with and without `code`/`reason`.
   - Run `just check`.

Public API: none. Wire: none.

## Related

- [Remove DOM-only globals from @moq/net and @moq/qmux .d.ts and declare npm engines](/quest/0.23/js-net-dom-free-dts-and-engines.md) - companion `0.23` quest declaring npm `engines` and fixing DOM-free server TypeScript compilation
- [Expose structured connection state and bounded fault ring-buffer handle on js/net Connection](/quest/0.22.x/js-net-connection-diagnostics.md) - structured connection fault timeline in `@moq/net`
