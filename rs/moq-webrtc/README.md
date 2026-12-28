# moq-webrtc

[![crates.io](https://img.shields.io/crates/v/moq-webrtc)](https://crates.io/crates/moq-webrtc)
[![docs.rs](https://docs.rs/moq-webrtc/badge.svg)](https://docs.rs/moq-webrtc)

Publish WebRTC input to MoQ with WHIP or play a MoQ broadcast over WHEP.
This local WHEP example takes an origin consumer and shares one UDP socket across viewers.

```bash
cargo add moq-webrtc axum
```

```rust
let server = moq_webrtc::Server::bind("127.0.0.1:0".parse()?, Default::default()).await?;
let app = axum::Router::new().nest("/whep", server.subscribe_router(origin));
```

With `default-features = false`, use `Server::bind` with `whip::accept` or
`whep::accept` in your own HTTP handlers. Enable any of the default features independently.

- `server` provides axum routers without authentication. Authorize requests before serving them.
- `demux` adds `Server::feed` to share a QUIC listener's UDP port via `moq-tokio`.
- `client` adds the reqwest dialer. Build it with `Client::new(Default::default())?`,
  then call `client.pull(Pull::new(url, &publisher, path))` for WHEP or
  `client.publish(Push::new(url, source))` for WHIP. Await each call for the session's lifetime.

The `test-support` feature enables simulated networking for tests.

[WebRTC gateway](https://doc.moq.dev/bin/webrtc) · [API reference](https://docs.rs/moq-webrtc) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-webrtc/src/lib.rs)
