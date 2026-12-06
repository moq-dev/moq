# Migrating @moq/qmux

How to update your code for each breaking change, newest first.

## 0.3 -> 0.4

### `Session` is a named export, and `install()` is gone ([#8296](https://github.com/moq-dev/moq/pull/8296), [#8461](https://github.com/moq-dev/moq/pull/8461))

`import Session from "@moq/qmux"` becomes `import { Session } from "@moq/qmux"`.

`install()` and `InstallOptions`, which set `Session` as the global `WebTransport` polyfill, are
removed. Construct `Session` directly, or assign it yourself:

```ts
import { Session } from "@moq/qmux";
globalThis.WebTransport ??= Session as unknown as typeof WebTransport;
```

### `Session` has its own types instead of the WebTransport DOM types ([#10695](https://github.com/moq-dev/moq/pull/10695), [#7256](https://github.com/moq-dev/moq/pull/7256))

`Session` no longer declares `implements WebTransport`, though it is still assignable to it,
and no exported type references a `WebTransport*` DOM type:

- `close()` takes, and `closed` resolves to, the new `CloseInfo`.
- `createBidirectionalStream` and `incomingBidirectionalStreams` yield the new
  `BidirectionalStream` (a `ReceiveStream` and a `SendStream`), and `createUnidirectionalStream`
  resolves to a `SendStream`.
- `SendStreamOptions` is `{ sendOrder?, waitUntilAvailable? }`; it drops `sendGroup`, which was
  never honored.
- `SessionOptions` no longer extends `WebTransportOptions`: it keeps `requireUnreliable` and
  `serverCertificateHashes`, and drops the rest, such as `allowPooling` and
  `congestionControl`, which were ignored.
- `SessionError` and `StreamError` no longer implement `Pick<WebTransportError, ...>`; their
  `source` and `streamErrorCode` fields are unchanged.

`session.datagrams` is the new `Datagrams` interface instead of the `Datagrams` class, without
its `push`, `setMaxDatagramSize`, and `close` mutators; the session owns delivery, the
negotiated size, and teardown. Use `readable`, `writable`, and `maxDatagramSize`. Setting
`incomingMaxAge` or `outgoingMaxAge` to anything but `null`, or `outgoingHighWaterMark` to
anything but 1024, throws `NotSupportedError` instead of being ignored, and
`incomingHighWaterMark` applies to later arrivals at once (below 1 clamps to 1; negative or
`NaN` throws `RangeError`).

### Only QMux draft-00, 01 and 02 are supported

The legacy `webtransport` subprotocol and implicit fallback are removed. Offer a supported `qmux-NN` or `qmux-NN.<application>` subprotocol. Reject upgrades when `selectSubprotocol` returns `undefined`; accepted sockets without a supported negotiated value now reject `ready` and `closed`. Pass `{ protocol }` to `Session.accept` if the host does not expose it on the socket.

### Receive windows, one stream limit, and `Duration` timeouts

Rename `maxData` to `receiveWindow`. Replace `maxStreamDataBidiLocal`,
`maxStreamDataBidiRemote`, and `maxStreamDataUni` with one `streamReceiveWindow` for every
stream, and `maxStreamsBidi` and `maxStreamsUni` with one `maxStreams`, the number of
streams the peer may open in each direction (take the larger if they differed; the
default stays 100). Replace bigint milliseconds in `maxIdleTimeout` with an `@moq/clock`
`Duration` in `idleTimeout`, or `null` to disable it: `{ idleTimeout: Duration.secs(30) }`.
New `handshakeTimeout` (a `Duration`, default 10 s, or `null` to wait indefinitely) bounds
how long `ready` waits for the peer's transport parameters. Durations must be positive;
zero is refused. Sizes and counts (`maxStreams`, `receiveWindow`, `streamReceiveWindow`,
`maxRecordSize`, `maxDatagramFrameSize`) are non-negative safe-integer numbers, not bigints:
write `65536`, not `65536n`, and `maxRecordSize` is at least 16382. Set `maxDatagramFrameSize` to a positive number or `null` to
disable it, replacing zero. Removed or unknown config keys throw `Unsupported QMux config setting`, and
malformed values are refused before transport setup; an optional field set to `undefined`
uses its default.

### `ready` waits for the peer's transport parameters ([#8054](https://github.com/moq-dev/moq/pull/8054))

`Session.ready` resolves once the peer's QMux transport parameters arrive, not when the
WebSocket opens. A peer that sends none within `handshakeTimeout` (default 10 s) closes the
session with "handshake timeout".

### Accepted bidi streams hold credit until both halves end

A peer's bidirectional stream returns its `MAX_STREAMS` credit only once it is accepted and both halves have ended, as in QUIC. Close or abort the writable of every accepted bidi stream, even one you never write to, or the peer eventually runs out of streams to open.

### `@moq/web-socket-stream` is folded into `@moq/qmux`

`@moq/qmux` is now built and published from [moq-dev/moq](https://github.com/moq-dev/moq/tree/main/js/qmux) and no longer depends on `@moq/web-socket-stream`, which is deprecated.
Import the socket types `Session` accepts, `WebSocketLike` and `WebSocketStreamLike`, from `@moq/qmux`.
The standalone `WebSocketStream` ponyfill, `openWebSocketStream`, and its global `install()` are not exported; keep `@moq/web-socket-stream@0.1` pinned if you used them directly, or use the native `WebSocketStream`.

### `serverCertificateHashes` throws

`new Session(url, { serverCertificateHashes })` with a non-empty list now throws instead of warning and connecting without pinning, since WebSocket can't enforce it.
Omit the option when falling back to WebSocket; the platform's certificate validation applies there.
