# moq-rtmp

RTMP / enhanced-RTMP gateway for Media over QUIC: contribution ingest and egress.

RTMP carries FLV-format audio/video. This crate runs an RTMP server that bridges
both directions with [`moq-mux`](../moq-mux): on **publish** it re-wraps a
client's messages as FLV tags, demuxes them, and publishes the result into a MoQ
origin as ordinary broadcasts; on **play** it subscribes to a broadcast from the
origin, muxes it back to FLV, and streams the tags down to the player. It's the
sibling of `moq-srt`, `moq-cli` HLS import/export, and `moq-webrtc`'s WHIP/WHEP. Both
legacy RTMP (H.264 + AAC) and enhanced RTMP (E-RTMP: HEVC, AV1, VP9, Opus, AC-3)
work in each direction, since the codec handling lives in the `moq-mux` FLV
demuxer/muxer. Pure Rust: the protocol is provided by
[`kodecs-rtmp`](https://github.com/moq-dev/kodecs/tree/main/kodecs-rtmp), with no librtmp or ffmpeg dependency.

## Library

### `Server` / `Request`

Drive the `Server` against your own origin. `accept` runs the handshake and the
connect exchange, then yields a `Request` once the client wants to publish or
play. The `Request` is either a `Publish` or a `Play`; you inspect the app and
stream key, make a decision, and `accept` or `reject` it. This mirrors
`moq-tokio`'s `Server` / `Request`, so there's no callback: the routing and auth
policy live in your loop.

```rust
let mut server = moq_rtmp::Server::bind("0.0.0.0:1935".parse()?).await?;
let consumer = origin.consume(); // players are served out of this
loop {
    let request = server.accept().await;
    let origin = origin.clone();
    let consumer = consumer.clone();
    // Spawn per connection: `accept` pumps media for the whole connection, so
    // handling it inline would serialize clients.
    tokio::spawn(async move {
        // Treat the stream key as a token (e.g. a moq-auth JWT) and the app as
        // the broadcast path. Verify however you like; the origin can be scoped
        // per token with `with_root` / `scope`.
        match request {
            moq_rtmp::Request::Publish(publish) => match authorize(publish.app(), publish.stream_key()).await {
                Ok(path) => { let _ = publish.accept(moq_rtmp::Import::new(&origin, path)).await; }
                Err(err) => { let _ = publish.reject(&err.to_string()).await; }
            },
            moq_rtmp::Request::Play(play) => match authorize(play.app(), play.stream_key()).await {
                Ok(path) => { let _ = play.accept(moq_rtmp::Export::new(&consumer, path)).await; }
                Err(err) => { let _ = play.reject(&err.to_string()).await; }
            },
            _ => {} // Drop unsupported request types.
        }
    });
}
```

### RTMPS (RTMP over TLS)

Two ways to serve `rtmps://`:

- **Let the gateway terminate TLS.** Call `Server::with_tls` with
  `Tls::Optional` and a `rustls::ServerConfig`, and the listener serves RTMPS
  alongside plaintext RTMP on the same port: a client that opens with a TLS
  ClientHello is TLS-terminated, any other is served as plaintext. Build the
  config from a `moq_tokio::tls::Listen` instance (RTMPS has no ALPN), or supply
  any `rustls::ServerConfig`. `Tls::Required` serves RTMPS only: a plaintext
  client is refused at its first byte, so stream keys never cross the network
  unencrypted.

  ```rust
  let mut tls = moq_tokio::tls::Listen::default();
  tls.generate = vec!["your-domain.com".to_string()]; // or set tls.cert / tls.key
  let server_config = tls.server_config(vec![])?; // RTMPS has no ALPN

  let server = moq_rtmp::Server::bind("0.0.0.0:1935".parse()?)
      .await?
      .with_tls(moq_rtmp::Tls::Required(server_config)); // or Tls::Optional: rtmp:// too
  ```

- **Bring your own transport.** Accept the connection and complete the TLS
  handshake yourself (or use any other `AsyncRead + AsyncWrite` stream: a proxy
  socket, a test pipe), then hand the established stream to `Request::handshake`,
  which runs the RTMP handshake and yields the same `Request`:

  ```rust
  moq_rtmp::configure_socket(&tcp, peer); // Nagle off, keepalive on
  let tls = acceptor.accept(tcp).await?; // your tokio_rustls TlsAcceptor
  if let Some(request) = moq_rtmp::Request::handshake(tls, peer).await? {
      // authorize, then match on Request::Publish / Request::Play and accept it
  }
  ```

  When the transport is a `TcpStream` you own, call `configure_socket` on it
  first; `Server` does this for every socket it accepts. Its keepalive is the
  only thing that reaps a **play** session whose viewer vanished without a FIN:
  a publisher that sends no media for 30 seconds is dropped, but a play session sitting on
  a quiet broadcast neither reads nor writes, so nothing else would notice.

### Forwarding a publish

`Publish::forward` tees an accepted publish: it publishes into the origin like
`accept` and relays the client's audio, video, and AMF0 script data messages
(captions and enhanced-RTMP multitrack included) to a remote server unchanged, with
their timestamps. AMF3 data messages are skipped, as they are by `accept`. It takes the remote publish still being opened and starts it once
the broadcast path is reserved: the client hears it succeeded only once the
remote agreed, is rejected when the remote refuses, and a client that leaves
first drops the dial unfinished:

```rust
let dial = async {
    let remote = moq_rtmp::Client::connect(moq_rtmp::Connect::new(url).with_tls(tls)).await?;
    remote.forward(remote_stream_key).await
};
// One deadline over the whole dial. The refusal sent to the client when it fails
// runs after it, under its own 5 second budget.
let dial = async {
    kio::clock::timeout(Duration::from_secs(5), dial)
        .await
        .map_err(|_| moq_rtmp::Error::Session("the remote did not accept in time".into()))?
};
publish.forward(moq_rtmp::Import::new(&origin, path), dial).await?;
```

`Client::connect` only sets up the transport; the remote is first spoken to by `forward`,
`publish`, or `pull`. To have a destination ready ahead of its source, call `forward` early
and hold the `Forward`, reading and flushing it so the remote's pings are answered.

Either side ending ends both: the remote failing or closing drops the client,
and the client unpublishing or disconnecting does the same at the remote. The
client runs at the remote's pace, as it would dialing the remote directly, and
nothing is transcoded, so the remote must take the client's codecs and framing.

To keep the remote running when the local broadcast fails (a refused path, a timestamp
restart), pass `Isolation::ProtectRemote` to `Publish::forward_with`, which reports how
each leg ended:

```rust
let ended = publish
    .forward_with(moq_rtmp::Import::new(&origin, path), dial, moq_rtmp::Isolation::ProtectRemote)
    .await;
if let Err(err) = &ended.local {
    tracing::warn!(%err, "the broadcast failed");
}
ended.remote?;
```

For custom fanout, other failure policies, or mid-stream target switching,
call `Publish::open` to read raw `Message`s (`Audio`, `Video`, `Data`) directly
and feed them into any number of `Import::open` (`Importer`) and `Client::forward`
(`Forward`) sinks under your own scheduling and failover policy. `open` tells the
client its publish succeeded, so open the sinks it needs first (`Import::open`
reserves the broadcast path) and `reject` the publish when one fails. Race that
work against `Publish::closed`, which resolves when the client hangs up:

```rust
let remote = tokio::select! {
    biased;
    err = publish.closed() => return Err(err.into()),
    remote = dial => remote?,
};
let published = publish.open().await?;
```

A sink added to a live publish has missed its codec configuration. Pass every message to a
`HeaderCache`, then at the next `Message::is_video_keyframe` send the sink the cache's `snapshot`
ahead of that keyframe.

## CLI

A command-line interface is provided by the [`moq-cli`](../moq-cli) binary, on
top of this library. Its listener bridges the single `--broadcast` and ignores
the RTMP app and stream key; see [`doc/bin/rtmp.md`](../../doc/bin/rtmp.md).

## Auth

The library authenticates nothing on its own: your accept loop decides. Verify
each request (e.g. the stream key as a moq-auth JWT, the app as the broadcast
path) before accepting it, and scope the origin per token. Any number of players
can play the same path, and a play waits for its broadcast to be announced.
