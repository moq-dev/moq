# moq-hls

[![crates.io](https://img.shields.io/crates/v/moq-hls)](https://crates.io/crates/moq-hls)
[![docs.rs](https://docs.rs/moq-hls/badge.svg)](https://docs.rs/moq-hls)

Import HLS into MoQ or serve HLS playlists, DASH manifests, and CMAF segments from
MoQ broadcasts. Given an origin consumer, mount the export router in your axum app.

```bash
cargo add moq-hls axum
```

```rust
let server = moq_hls::Server::new(origin, Default::default());
let app = axum::Router::new().nest("/media", server.router());
```

Add access control before exposing the router. The default `server` feature enables
`async` and includes the HTTP server. For import and export without axum, disable
default features and enable only `async`.

[HLS and DASH](https://doc.moq.dev/bin/hls) · [API reference](https://docs.rs/moq-hls) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-hls/src/lib.rs)
