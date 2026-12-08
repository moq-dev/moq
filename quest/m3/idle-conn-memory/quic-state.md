# [M] An established idle QUIC connection drops what it no longer needs

## Goal

Once the handshake is confirmed, a kuic server connection no longer
holds the buffers and state only the handshake uses, while what later code
reads stays (the negotiated parameters, and the peer identity WebTransport
reads through `TlsSession::peer_identity` after CONNECT). An idle
connection's sent-packet tracking holds about what its few in-flight packets
need rather than a 64-slot chunk.

## Plan

[moq-dev/moq#9827](https://github.com/moq-dev/moq/pull/9827) landed most of it:
a confirmed server frees its rustls session, sent-packet chunks start at 4
slots, discarded packet spaces free their buffers, and `prev_path` is boxed. In the kuic sim, an idle
server connection's heap went from 17.8 KB to 6.2 KB and its inline
`Connection` from 8,240 B to 7,712 B.

What remains is the Initial and Handshake spaces, inline for the connection's
whole life: each level's `PacketSpace` (368 B) in `Conn::spaces`
(`rs/kuic/src/connection/mod.rs`), and path 0's `NumberSpace`s (432 B each)
in `Path::spaces`, the one-path route's `[NumberSpace; 3]`. Move them behind a
box that is freed once both are discarded. That means auditing the ~90
`spaces[...]` index sites that can name a discarded space, since any site the
audit misses becomes a panic a peer can trigger. One way to do it: a `Spaces`
type whose reads of a discarded space return a shared empty space and whose
writes cannot reach one by construction. The audit runs the `fuzz` connection
target over the state machine before the PR is ready, so a missed site shows
as a crash there rather than in production.

The connection is now `Conn<R: Route>` (`rs/kuic/src/connection/mod.rs`),
and the layout test in `rs/kuic/src/connection/route.rs` holds the one-path
route to a size ceiling, so this change lowers that ceiling to the size it
measures.

The maintainer chose (2026-11-28) to do this as its own work after the 0.22.0
cut, not in #9827 and not dropped.

The scheduler's emptied B-tree roots (a 1.3 KB leaf once any stream has sent)
also stay: freeing them whenever a queue drained cost up to five allocation
and free pairs per paced datagram (round 1 review of #9827). Free them only on
a signal that the connection went idle, if one appears.

The rest of the profile's items stay: the current and next 1-RTT keys
(precomputed so a spoofed key phase costs nothing), BBRv3's state, the stream
waits table (entries live only while a waiter is), and `kongest::Lost`
(only a temporary `Vec` in `detect_lost_packets`; nothing keeps one).

## Waiting

- moq-dev/moq: the `0.22.0` release ships; the maintainer deferred this work past
  the cut. Check that the cut merged into `release`: `git show
  origin/release:rs/moq-net/Cargo.toml` reads `version = "0.22.0"` or later.

## Related

- [The multipath protocol](/quest/m3/quic-multipath/core.md) - puts the many-path route's spaces behind `Route::Spaces` with the handshake pair boxed on path 0 (`NumberSpaces::end_handshake`, which the one-path route leaves a no-op): the same seam, so whichever lands second builds on the first's type
