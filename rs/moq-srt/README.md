# moq-srt

SRT gateway for Media over QUIC, both directions.

SRT carries MPEG-TS. This crate runs an SRT listener and routes each connection
by its stream id `m=` mode:

- `m=publish` (the default): ingest. Demux the connection's transport stream
  with [`moq-mux`](https://github.com/moq-dev/moq/tree/main/rs/moq-mux) and publish it into a MoQ origin as an ordinary
  broadcast. The contribution-ingest analogue of `moq-cli` HLS import and
  `moq-webrtc`'s WHIP. Only the default demux mode logs per-stream counters
  once a second, naming any PID that goes silent behind a running mux.
- `m=request`: egress. Re-mux a broadcast from the origin back to MPEG-TS and
  stream it to the caller, so `vlc srt://...` and `ffmpeg -i srt://...` can play
  any broadcast the origin carries (H.264/H.265 video, AAC/AC-3/MP2 audio).

Pure Rust: SRT is provided by the sans-io [`kodecs-srt`](https://crates.io/crates/kodecs-srt), driven on tokio here, with no libsrt or ffmpeg runtime dependency. The interop tests use FFmpeg with libsrt from the repository’s Nix dev shell.

## Library

Drive `Server` / `Request` against your own origin, mirroring `moq-tokio`'s
`Server` / `Request`: the routing and auth policy live in your accept loop.

For one broadcast, `Server::accept_publish` or `Server::accept_play` supplies
the direction and accepts callers with no stream ID. With `Server::accept`,
the direction and resource come from the SRT stream ID:

- Standard form `#!::r=<resource>,m=<mode>` -> `<resource>`, with `m=request`
  selecting egress and anything else (including absent) selecting ingest.
- Otherwise the raw stream id (e.g. OBS-style `app/key`), always ingest.

A request waits for its broadcast to be announced, so a player may connect
before the publisher does. Set `Import::mode` and `Export::passthrough`
to carry a complete multiplex verbatim, paced by PCR at the negotiated delay.
By default, a multi-program feed is refused. Set `Import::mode` to
`ImportMode::Semantic(Some(Program::One(n)))` to publish one program or
`ImportMode::Semantic(Some(Program::All))` to publish each on its own
broadcast under the path, such as `live/cam0/1` and `live/cam0/2`.

```rust
let mut server = moq_srt::Server::bind("0.0.0.0:9000".parse()?, moq_srt::Config::default()).await?;
while let Some(request) = server.accept().await {
    // Inspect `request.resource()` / `request.stream_id()` (treat the stream id
    // as a token if you like), verify it, and pick the broadcast path.
    // Deny either direction with request.reject(moq_srt::Reject::Forbidden).await?
    match request {
        moq_srt::Request::Publish(publish) => {
            let origin = origin.clone();
            tokio::spawn(async move {
                let path = moq_net::Path::from_static("live/cam0");
                publish.accept(moq_srt::Import::new(&origin, path)).await
            });
        }
        moq_srt::Request::Play(play) => {
            let consumer = consumer.clone();
            let path = moq_net::Path::from_static("live/cam0");
            tokio::spawn(async move { play.accept(moq_srt::Export::new(&consumer, path)).await });
        }
        _ => continue, // Drop unsupported request types.
    }
}
```

### One port with QUIC

With the `demux` feature, `Server::feed` serves SRT on a QUIC listener's port instead of binding its own:
pass it the `moq_tokio::quic::demux::Demux::srt` feed of the demux the QUIC
server runs (`moq_relay::Relay::srt` for an embedded relay). The demux sends
each SRT caller's handshake to the feed, and the listener pins the caller's
address to SRT once the handshake completes, so the rest of its session reaches
SRT whatever its first byte, while QUIC from any other address stays QUIC.

```rust
let mut server = moq_srt::Server::feed(relay.srt().expect("the relay serves QUIC"), moq_srt::Config::default())?;
```

### Rate caps

Set `Import::rate` to a `moq_net::bandwidth::Limit` to cap the MPEG-TS a
publisher sends. SRT has no receiver backpressure, so a publisher past the cap
plus its burst is closed with `Error::RateLimited`.

Set `Export::rate` to cap the media a player pulls or a dial-out restream sends,
retransmissions included. A group that starts past the cap plus its burst is
skipped whole, and one that started is paced to its end. MPEG-TS, SRT, and UDP
overhead is not counted, except that a passthrough multiplex counts whole TS
packets. Traffic stats still count a skipped group; `Export::wire` counts what
was sent.

Either limit is live: changing it applies to every session that shares it.

### Encryption

Set `Import::encryption` or `Export::encryption` to encrypt a connection with
AES, keyed from a 10 to 79 byte passphrase. It is chosen per connection, so an
accept loop can pick it from the stream id before the handshake completes. A
caller with the wrong passphrase, or with none, is refused during the handshake,
and so is an encrypted caller accepted without one, each with libsrt's reason
and a typed `Error::Refused`; the listener keeps serving everyone else. `Client`
encrypts its call with the same fields. `Encryption::key_size` (`KeySize::Aes128`,
`KeySize::Aes192`, or `KeySize::Aes256`; default AES-128) is the AES key length a
`Client` encrypts with, and the shortest a listener accepts: a caller with a
shorter key is refused with `Refused::Unencrypted`.

For `moq import srt` and `moq export srt`, set `MOQ_SRT_PASSPHRASE` or pass
`--passphrase`. A listener uses one passphrase for all callers. A dial can
instead take `?passphrase=…` in its SRT `--connect` URL. `--pbkeylen` or
`MOQ_SRT_PBKEYLEN` (`16`, `24`, or `32` bytes) sets a dial's AES key length, also
`?pbkeylen=` in its URL, or the shortest a listener accepts.
Prefer the environment variable to keep the passphrase out of command arguments.

`accept` runs the handshake and the session in one future. To admit, meter, or
log only sessions whose handshake succeeded, complete the handshake before
choosing how to serve the connection. Leave `encryption` unset on the
`Import` or `Export` passed to `serve`. Setting it after the handshake aborts
the connection with `Error::EncryptionOnServe`.

```rust
let encryption = passphrase.map(moq_srt::Encryption::new);
match request.handshake(encryption.as_ref()).await? {
    moq_srt::Connected::Publish(published) => published.serve(moq_srt::Import::new(&origin, path)).await?,
    moq_srt::Connected::Play(played) => played.serve(moq_srt::Export::new(&consumer, path)).await?,
    _ => {} // Drop unsupported directions.
}
```

## CLI

A command-line interface is provided by the [`moq-cli`](https://doc.moq.dev/bin/cli) binary, on
top of this library. Its listener bridges the single `--broadcast` and accepts
callers without a stream ID. See [`doc/bin/srt.md`](https://doc.moq.dev/bin/srt).
