# [M] WebRTC on the shared socket

## Goal

`moq-webrtc`'s server serves WHIP and WHEP media from a socket it is fed rather
than one it binds: datagrams arrive from the demux's WebRTC hook, replies go
out through the shared socket, ICE candidates advertise the shared address,
and every 4-tuple ICE selects is pinned to WebRTC in the demux's flow table.
Binding its own socket keeps working unchanged.

## Plan

Decided 2026-10-05: this is upstream's work, reversing the 2026-09-30
narrowing that left `Mux::feed` to the embedder. `moq-webrtc` is an upstream,
generic crate, so every embedder of the one-port demux gets WebRTC without
reaching into its internals. A standalone `moq-webrtc` quest was rejected: the
work only matters beside the demux, so it ships in this line.

Decided 2026-10-05: the API is a socket choice in the server config plus a
send trait, not a public `Mux` with a `feed()` method, so the mux stays
crate-private and one code path serves both cases. A sketch, to adjust as
the implementation settles:

```rust
pub trait Transmit: Send + Sync + 'static {
    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8], dst: SocketAddr) -> Poll<io::Result<usize>>;
}

pub enum Socket {
    Bind(SocketAddr), // today's behavior
    Fed {
        recv: mpsc::Receiver<(Bytes, SocketAddr)>,
        send: Arc<dyn Transmit>,
        advertised: Vec<SocketAddr>,
        pinned: mpsc::Sender<SocketAddr>,
    },
}
```

Build on moq-webrtc's ICE module (split out in #5702) rather than beside it.

Found 2026-11-14 by the [feature review](https://github.com/moq-dev/moq/pull/8764):
the one-port demux already hands WebRTC its share of the port as
`moq_tokio::quic::demux::WebRtc` (`rs/moq-tokio/src/quic/demux.rs`), with
`poll_recv`, `poll_send`, and a `pin` that releases on drop, reached through
`Relay::webrtc()`; only tests call either today. Consume that handle instead
of the sketch's `mpsc` channels and new send trait, which `rs/AGENTS.md`'s
rule against `tokio::sync` in libraries rules out.
moq-webrtc's `ice::Socket { udp, locals, inbound }` already separates the advertised
host candidates (`locals`, from `ice_candidates`) from the bound address and
takes routed datagrams on its `Inbound` queue, and the server mux
(`rs/moq-webrtc/src/server/mux.rs`) already routes its own `recv_from` loop
into per-session `Inbound`s. What is left is the send side and the mux's
read loop: moq-webrtc's `ice::Socket`'s `udp: Arc<UdpSocket>` becomes
`Arc<dyn Transmit>` (`Transmit` lives in moq-webrtc's ICE module, and `UdpSocket`
implements it, so the bound case behaves as today), and a fed mux routes
datagrams from the demux hook instead of reading a bound socket. Adapt the
sketch above to that: `advertised` is `ice_candidates`, and `recv` feeds
the mux's existing router; the `Socket` enum is replaced by a second
constructor (below). Address-family mapping follows the real socket,
not the advertisement: a dual-stack socket bound to `[::]` may advertise a
public IPv4 address, so the `Transmit` impl owns the IPv4-mapped conversion
moq-webrtc's ICE module applies today. Received and pinned addresses use the same
moq-webrtc's `ice::canonical` form the demux's flow table keys on, or no pin ever
matches.
When ICE selects a pair, the remote address goes out on `pinned`, so the
demux routes that tuple to WebRTC before any SRT test (see the
[questline README](/quest/0.22.x/one-port/README.md)). A pin also has to be
released when its session ends or ICE moves to another pair: either an
unpin message or idle expiry in the flow table, as SRT's pins have.

The demux side has landed: `moq_tokio::quic::demux::WebRtc` (from
`Demux::webrtc`, or `moq_relay::Relay::webrtc` for an embedded relay) yields
ICE checks and responses, DTLS, and RTP as `Datagram`s whose `remote` is already in
moq-webrtc's `ice::canonical` form, sends a `Transmit` from the shared port (mapping an
IPv4 destination for an AF_INET6 socket), and pins a remote with `pin`, which
returns a guard that releases the pin on drop. So the fed `Socket` takes a
`WebRtc` rather than the channels in the sketch, and the mux holds a `Pin` per
selected pair, dropped when its session ends or ICE moves. A feed's `recv`
returns `None` once the listener is gone.

Settled 2026-11-16 by the bind at startup: the socket is the constructor's,
not the config's. `Server::bind(addr, config).await` binds its own socket, and
`server::Config` holds only `ice_candidates` and stays `Clone`; there is no
`Socket` enum. The feed adds a second constructor, such as
`Server::feed(webrtc, config)`, taking the `WebRtc` handle by value, so it is
an addition, not a break. Its `ice_candidates` are the shared address to
advertise, sent as given (port 0 takes the socket's port). The fed mux has
nothing to bind, and a dropped feed should fail the server loudly rather than
idle.

Noted 2026-10-31 from [moq-dev/moq#7095](https://github.com/moq-dev/moq/pull/7095):
its demux `Datagram` carries no ECN marks or kernel receive timestamp. If
the fed mux's RTP congestion control needs either, add them to the demux
here rather than reading them around it.

Tests: a fed mux completes ICE and DTLS with a client through an in-memory
`Transmit`, reports the selected tuple on `pinned`, and releases it when the
session closes. A fed dual-stack socket serves an IPv4 peer. The existing
bound tests keep passing.

Landed 2026-12-06 as [moq-dev/moq#10317](https://github.com/moq-dev/moq/pull/10317)
and reverted to keep the 0.22 additive phase. It accidentally broke two
published APIs: `moq_webrtc::Server` lost `UnwindSafe` and `RefUnwindSafe`
through the fed `Mux`'s internals (found by the API diff against 0.22.0), and
`moq_tokio::quic::demux::Demux::webrtc` changed from `-> WebRtc` to
`-> Option<WebRtc>` (found in review; cargo-semver-checks has no lint for it),
against the [questline's](/quest/0.22.x/one-port/README.md) decision that it keeps
returning the feed.

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ re-land from
`#10317`'s diff additively now during `phase = "additive"`, keeping `UnwindSafe`
and `RefUnwindSafe` on `moq_webrtc::Server` and preserving
`Demux::webrtc() -> WebRtc` (adding a separate fallible method if needed), and
drop the `phase = "api"` wait (rejected: waiting for `phase = "api"` to re-land
an accidental break).

Public API: additive (`Server::feed` in `moq-webrtc`, plus possibly a separate fallible `Demux` accessor in `moq-tokio`). Wire: none.
