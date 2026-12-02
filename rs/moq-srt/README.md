# moq-srt

SRT gateway for Media over QUIC, both directions.

SRT carries MPEG-TS. This crate runs an SRT listener and routes each connection
by its stream id `m=` mode:

- `m=publish` (the default): ingest. Demux the connection's transport stream
  with [`moq-mux`](../moq-mux) and publish it into a MoQ origin as an ordinary
  broadcast. The contribution-ingest analogue of `moq-cli` HLS import and
  `moq-webrtc`'s WHIP. Once a second it logs the importer's per-stream counters
  the way `moq import ts` does, so a PID that goes silent behind a running mux
  is named.
- `m=request`: egress. Re-mux a broadcast from the origin back to MPEG-TS and
  stream it to the caller, so `vlc srt://...` and `ffmpeg -i srt://...` can play
  any broadcast the origin carries (H.264/H.265 video, AAC/AC-3/MP2 audio).

Pure Rust: SRT is provided by the sans-io [`kodecs-srt`](https://crates.io/crates/kodecs-srt), driven on tokio here, with no libsrt or ffmpeg dependency.

`kodecs-srt` takes [`kio`](https://crates.io/crates/kio)'s `Instant`, so both
must resolve to one `kio`. From crates.io they do. A workspace that takes
`moq-srt` by git or path needs this repository's `kio` patch in its own root
`Cargo.toml`, since Cargo ignores a dependency's patches, pointing at the same
source it takes `moq-srt` from:

```toml
[patch.crates-io]
# Taking moq-srt by path:
kio = { path = "<moq>/rs/kio" }
# Or by git, with the same URL and rev/branch/tag as the moq-srt dependency:
# kio = { git = "https://github.com/moq-dev/moq", rev = "<rev>" }
```

## Library

Drive `Server` / `Request` against your own origin, mirroring `moq-tokio`'s
`Server` / `Request`: the routing and auth policy live in your accept loop.

Each request's direction and resource come from its SRT stream id:

- Standard form `#!::r=<resource>,m=<mode>` -> `<resource>`, with `m=request`
  selecting egress and anything else (including absent) selecting ingest.
- Otherwise the raw stream id (e.g. OBS-style `app/key`), always ingest.

A request waits for its broadcast to be announced, so a player may connect
before the publisher does. A multi-program feed is refused unless
`Import::program` picks one program (`Program::One(n)`) or every program
(`Program::All`), which publishes each on its own broadcast under the path:
`live/cam0/1`, `live/cam0/2`, and so on.

```rust
let mut server = moq_srt::Server::bind("0.0.0.0:9000".parse()?, moq_srt::Config::default()).await?;
while let Some(request) = server.accept().await {
    // Inspect `request.resource()` / `request.stream_id()` (treat the stream id
    // as a token if you like), verify it, and pick the broadcast path.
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
    }
    // ...or call `.reject(moq_srt::Reject::Forbidden)` on the `Publish` /
    // `Play` instead of `.accept()` to deny it.
}
```

## CLI

A command-line interface is provided by the [`moq-cli`](../moq-cli) binary, on
top of this library. Its listener bridges the single `--broadcast` and ignores
the stream id; see [`doc/bin/srt.md`](../../doc/bin/srt.md).

SRT passphrase encryption is a separate, planned next step.
