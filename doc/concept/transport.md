---
title: Transport
description: QUIC, WebTransport, WebSocket fallback, raw QUIC, and local stream transports
---

# Transport

MoQ runs over QUIC. Every transport option below gives MoQ independent streams (and optional datagrams) in a different environment.

## Why QUIC

RTMP, HLS, and HTTP/2 multiplex over a single TCP stream, so one lost packet stalls everything behind it and latency climbs. QUIC ([RFC 9000](https://datatracker.ietf.org/doc/html/rfc9000)) gives each stream independent ordering and flow control, plus:

- **Partial reliability**: reset a stale group stream mid-flight instead of retransmitting frames that are already too old.
- **Prioritization**: send audio and fresh video ahead of old video under congestion.
- **Built-in TLS, congestion control, and connection migration**: no need to reinvent them over raw UDP like WebRTC and SRT.

## Transport choices

| Transport | URL scheme | Used by | Notes |
| --- | --- | --- | --- |
| **WebTransport** | `https://` | Chrome, Edge, Firefox (153+) | QUIC over HTTP/3 in browsers; requires a trusted TLS certificate outside `localhost`. |
| **WebSocket fallback** | `wss://` (automatic) | Safari/WebKit, restricted networks | Raced automatically with QUIC via [qmux](/draft/qmux-websocket). Works everywhere, but subject to TCP head-of-line blocking; probes QUIC in the background to upgrade back. |
| **Raw QUIC** | `moql://`, `moqt://` | Native clients and relays | Skips the HTTP/3 handshake. Browsers automatically use WebTransport for these schemes. |
| **TCP / TLS / Unix** | `tcp://`, `tls://`, `unix://` | Same-host workers, LAN relays | QMux over streams. Avoids UDP overhead on uncongested local links; see [stream listeners](/bin/relay/auth#stream-listeners). |

`http://` is for local development only: it fetches the relay's self-signed certificate fingerprint unauthenticated and falls back to cleartext `ws://`. Never send production tokens over `http://`.

## WebSocket fallback

When UDP is blocked or a browser lacks stable WebTransport (such as Safari/WebKit), clients automatically race a `wss://` WebSocket carrying [qmux](/draft/qmux-websocket) streams. It works everywhere without configuration, though TCP head-of-line blocking can delay tracks during packet loss. Reconnecting clients periodically probe QUIC in the background and upgrade back once UDP succeeds.

## Custom Rust transports

`moq-net` is transport-agnostic and runs over its own poll traits. `moq-tokio` and `moq-uring` are the built-in adapters; see [`moq-net`](/lib/rs/moq-net).
