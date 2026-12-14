# Migrating moq-webrtc

How to update your code for each breaking change, newest first.

## moq-rtc 0.3 -> moq-webrtc 0.22

### `moq-rtc` is `moq-webrtc` ([#8122](https://github.com/moq-dev/moq/pull/8122))

Depend on `moq-webrtc` instead of `moq-rtc`, and rename `moq_rtc::` paths to `moq_webrtc::`.

### The server binds its UDP socket at startup ([#8935](https://github.com/moq-dev/moq/pull/8935))

`Server::new(config)` is `Server::bind(addr, config).await?`: pass the address you set as `udp_bind` (release defaulted to `0.0.0.0:0`).
`Server::local_addr()` reports the bound one.
`server::Config::ice_candidates` are advertised with their own ports: write the public port you forward to the bound one, or port 0 to keep the bound port.

### Ingest options move to `moq_mux::Ingest` ([#8299](https://github.com/moq-dev/moq/pull/8299), [#7729](https://github.com/moq-dev/moq/pull/7729))

`server::Config::{max_age, bandwidth, udp_bind}` and `client::Config::{max_age, bandwidth, ice_candidates}` are removed.
Pass a `moq_mux::Ingest` instead: `Server::publish_router(publisher, ingest, rate)`, or `whip::Request::ingest` for `whip::accept`.
`Ingest::max_age` defaults to `hang::container::MAX_AGE` (30 s); `None` sets no publisher limit.
A WHIP publisher is capped by the router's `rate` or `whip::Request::rate`, steering it with TIAS and REMB and closing a session past the cap plus its burst.

### One router path

`whip::router(server, publisher)` and `whep::router(server, subscriber)` are private.
Call `server.publish_router(publisher, ingest, rate)` (`rate` is `None` for uncapped) and `server.subscribe_router(subscriber)` instead.

### `accept` takes a request struct

`server::whip::accept(&server, &publisher, path, offer)` is `whip::accept(&server, whip::Request::new(&publisher, path, offer))`, and `whep::accept(&server, &subscriber, path, offer)` is `whep::accept(&server, whep::Request::new(&subscriber, path, offer))`.
The path is an `impl Into<moq_net::Path>`: pass a `Path`, from `moq_net::Path::new(s)?` or `moq_net::Path::from_static`. See moq-net's migration for the rest.

### `Client::new` is fallible ([#8229](https://github.com/moq-dev/moq/pull/8229), [#10687](https://github.com/moq-dev/moq/pull/10687))

`Client::new(config)` is `Client::new()`, which returns `Result<Client>`; add `?`. `client::Config` is removed.

### Client calls run the session

`Client::publish(url, source)` and `Client::pull(url, &broadcast, &catalog)` resolve once the session ends, instead of once it negotiates.
`publish` takes a resolved `moq_mux::Source` instead of an origin and path, and `pull` (formerly `subscribe(url, broadcast)`) takes the broadcast and the `moq_mux::catalog::Producer` its renditions are published on.

On DTLS close_notify, `pull` finishes the media tracks and catalog so readers can drain buffered frames. The caller still owns the broadcast.

Spawn or select on the future to run other work alongside it, and drop it to end the session.
A clean close resolves `Ok(())`. Losing ICE consent fails the session. A WHIP push requires a same-origin `Location` and sends a `DELETE` after closing. A `publish` whose source route fails errors, as does a WHEP server session's `Response::run`.

### A clean WHIP end lingers

After a `DELETE` or DTLS close_notify, a WHIP server session's `Response::run` finishes the ingest and resolves only once the finished broadcast has stayed up for the ingest's `moq_mux::Ingest::linger` (default 30 s).
Drop the future to close the broadcast early. A peer that vanishes without either signal closes it at once.

### Errors and re-exports ([#8268](https://github.com/moq-dev/moq/pull/8268), [#9930](https://github.com/moq-dev/moq/pull/9930), [#8247](https://github.com/moq-dev/moq/pull/8247), [#10687](https://github.com/moq-dev/moq/pull/10687))

- `Error::SessionNotFound` and `Error::SessionClosed` are removed.
- `Error` is `Clone`, so `Error::Io` holds an `Arc<std::io::Error>`; `From<std::io::Error>` still converts.
- `Error::Http` holds an opaque error instead of a `reqwest::Error`, and `?` no longer converts a `reqwest::Error` into `moq_webrtc::Error`.
- `moq_rtc::axum` and `moq_rtc::url` are removed: depend on `axum` and `url` directly.
