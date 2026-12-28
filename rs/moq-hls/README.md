# moq-hls

[![crates.io](https://img.shields.io/crates/v/moq-hls)](https://crates.io/crates/moq-hls)
[![docs.rs](https://docs.rs/moq-hls/badge.svg)](https://docs.rs/moq-hls)

Import HLS into MoQ or serve HLS playlists, DASH manifests, and CMAF segments from
MoQ broadcasts. Given an origin consumer, mount the export router in your axum app.

```bash
cargo add moq-hls axum
cargo add tokio --features rt
```

```rust
let (server, driver) = moq_hls::Server::new(origin, Default::default());
tokio::spawn(driver.run());
let app = axum::Router::new().nest("/media", server.router());
```

Run the driver alongside requests on your executor. All server clones share it,
and a recording can keep it running after the server drops.

Add access control before exposing the router. The default `server` feature includes
the HTTP server. For import and export without axum, disable default features.

[HLS and DASH](https://doc.moq.dev/bin/hls) · [API reference](https://docs.rs/moq-hls) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-hls/src/lib.rs)
