---
title: Transport
description: QUIC, WebTransport, the WebSocket fallback, raw QUIC, and stream listeners
---

# Transport

MoQ runs on QUIC. Every other transport on this page is a way to get a
QUIC-shaped connection (independent streams, optional datagrams) from a
particular environment.

## Why QUIC

HTTP/1 serialized requests; HTTP/2 multiplexed them but kept one TCP byte
stream, so one lost packet stalled everything. RTMP, HLS, and SRT have the same
head-of-line problem: old frames block new ones during congestion, and latency
climbs. QUIC ([RFC 9000](https://datatracker.ietf.org/doc/html/rfc9000)) gives
each stream its own ordering and flow control, so a lost packet only holds
back the stream it carried, plus:

- **Partial reliability.** A stream can be reset mid-flight. MoQ resets a group once it is too old to matter.
- **Prioritization.** The sender decides which stream's packet goes next, so new groups and audio starve old video rather than the other way around.
- **Encryption, congestion control, and connection migration** for free, from a library every HTTP/3 stack already ships.

"Just use UDP" is the road WebRTC and SRT took, and each had to reinvent all
of that. MoQ spends its effort on media instead.

## WebTransport (browsers)

[WebTransport](https://www.w3.org/TR/webtransport/) exposes QUIC streams to a
web page over an HTTP/3 `CONNECT`. Chrome and Edge (97+) and Firefox (114+)
support it. The TypeScript client is pickier than the browsers: it uses
WebTransport on Firefox only from 153 (earlier releases allow too few incoming
streams) and keeps Safari on the WebSocket fallback, since WebKit bugs stall
long sessions even though Safari 26.4 ships the API. Native
clients can use WebTransport too, but usually skip it.

## WebSocket fallback

Where UDP is blocked or WebTransport is missing, clients race a WebSocket
connection (`wss://`) and keep whichever wins. A small multiplexer,
[qmux](/draft/qmux-websocket), carries MoQ streams over the socket. It works
everywhere but cannot escape TCP head-of-line blocking, so priority and resets
only help once bytes leave the TCP queue. The fallback is automatic in every
client; the relay serves it on its `[web.http]` or `[web.https]` listener. A
reconnecting connection that lands on WebSocket probes QUIC in the background,
5 to 10 seconds in and then on a doubling backoff capped at one probe every 5
minutes. Once a probe gets through, it moves back the way it follows a GOAWAY:
the WebSocket session tells the relay it is leaving and keeps serving until the
QUIC session replaces it.

A `moq-tokio` client with a client certificate refuses to dial `http://`,
`ws://`, `tcp://`, or `unix://`: none can present the certificate to a server
it has authenticated, and `http://` trusts a fingerprint fetched over
plaintext. Dial `https://`, `wss://`, `moqt://`, `moql://`, or `tls://` instead.

Each side lets the other hold 10,000 streams open in each direction, as over
QUIC, since MoQ holds one per subscription and per live group. Set it with
`websocket.maxStreams` in `@moq/net` and `quic.max_streams` in `moq-tokio`.

A WebSocket session closes after 30 s without a frame, longer than QUIC's 10 s
because TCP's retransmit backoff can hold a probe back for seconds after an
outage. Set `websocket.idleTimeout` in `@moq/net` or `quic.idle_timeout` in
`moq-tokio` to change it. A quiet session probes its peer with a QMux PING, as
QUIC does, every 3/10 of the timeout or at `quic.ping_interval` in `moq-tokio`,
and reports it stale after two full intervals of silence. In `moq-tokio`, keep-alive
and RTT probes can fire up to an eighth early. Set the idle timeout to `null` and
`none` on both ends, with no `quic.ping_interval`, and a quiet session sends nothing at all, which lets a
server that sleeps between messages stay asleep; behind a proxy with its own
idle limit, such as Cloudflare's of about 100 s, expect the proxy to close it
instead. QMux negotiates the timeout and carries the probe only on drafts 01
and later: on a `qmux-00` session `@moq/net` runs no idle timer, `moq-tokio`
pings at the WebSocket layer instead, and neither reports the peer stale.

QUIC gets a head start in the race: 500 ms in `@moq/net` and 200 ms in
`moq-tokio`. Once WebSocket wins against a server, identified by the host and
port the fallback dials, later connects to that server race both transports at
once. The path and query, including a rotating `?jwt=` token, don't matter. A
QUIC win or probe against that server restores the head start, and so does the
end of the WebSocket session that won, so a redial after an outage prefers QUIC.

## Raw QUIC (native)

Native clients dial the relay directly with the MoQ ALPN, skipping the HTTP/3
handshake. The URL path and any `?jwt=` token travel in the MoQ `SETUP` message
instead of a `CONNECT` request, so the server sees the same thing either way.
On every transport, a SETUP token (moq-lite-07 and moq-transport) can carry
the credential in place of the query.
`moq-tokio` dials WebTransport for `https://` URLs; use `moql://` or `moqt://`
for raw QUIC. A browser cannot dial raw QUIC, so `@moq/net` reaches a `moqt://`
or `moql://` URL over WebTransport at the same host, port, and path.

## TCP and Unix sockets (local workers)

For trusted processes on the same host, the relay can accept the qmux wire
format over plain TCP or a Unix socket with no TLS. Gateways and stats
publishers use this to avoid UDP and certificate setup. Both listeners
authenticate through the same JWT and public-access rules as QUIC, and the Unix
socket can additionally allowlist the connecting process by uid, gid, or pid.
See [stream listeners](/bin/relay/auth#stream-listeners).

## Custom Rust transports

`moq-net` runs over its own poll traits, so a custom transport implements
those directly. `moq-tokio` and `moq-uring` are the built-in
adapters. See the [moq-net API](/lib/rs/moq-net).
