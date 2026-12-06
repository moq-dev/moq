# Migrating moq-rtmp

How to update your code for each breaking change, newest first.

## 0.3 -> 0.22

### Requests and the client take option structs ([#8299](https://github.com/moq-dev/moq/pull/8299), [#8744](https://github.com/moq-dev/moq/pull/8744), [#9930](https://github.com/moq-dev/moq/pull/9930))

| Before | After |
| --- | --- |
| `publish.with_max_age(..).with_bandwidth(..).accept(&origin, path)` | `publish.accept(Import::new(&origin, path))`, setting `import.ingest.{max_age, bandwidth, linger}` |
| `play.with_max_age(d).accept(&origin, path)` | `play.accept(Export::new(&origin, path))`, setting `export.delay = d` |
| `Client::connect(addr, app)` | `Client::connect(Connect::new("rtmp://host:1935/app".parse()?))`; `rtmps://` with `Connect::with_tls` |
| `Client::with_stream(stream, app)` | `Client::with_stream(stream, &url)` |
| `client.with_import_max_age(..).with_import_bandwidth(..).pull(key, &origin, path)` | `client.pull(Pull::new(key, &origin, path))`, setting `pull.ingest` |
| `client.with_export_max_age(d).publish(key, origin, path)` | `client.publish(Push::new(key, source))`, setting `push.delay = d`, with `source` a resolved `moq_mux::Source` |
| `DEFAULT_MAX_AGE`, `PUBLISH_IDLE_TIMEOUT` | removed |

`Ingest::max_age` defaults to `hang::container::MAX_AGE` (30 s); `None` sets no publisher limit.
The FLV release delay defaults to 500 ms instead of 2 s, and each frame is released that long after its decode time instead of dropping frames older than it.
An ingest that ends cleanly (an unpublish, or a remote's `NetStream.Play.Complete` or `NetStream.Play.Stop`) keeps its finished broadcast up for `Ingest::linger` (default 30 s) before `Publish::accept` or `Client::pull` resolves; drop the future to close it early.
`Client::publish` sends `deleteStream` when its broadcast finishes.

### `run` and `Config` are removed

`run`, `Config`, `ActivePaths`, and `PathGuard` are gone.
Loop on `Server::accept` and accept or reject each `Request` yourself, as the crate docs show.
Set TLS with `Server::with_tls(Tls::Off | Tls::Optional(config) | Tls::Required(config))` instead of `Config::tls` and `Config::plaintext`.
To keep the first publisher on a path, track the paths you accepted and reject a second publish to one of them.

### Server accepts and handshakes ([#9930](https://github.com/moq-dev/moq/pull/9930), [#8744](https://github.com/moq-dev/moq/pull/8744), [#8247](https://github.com/moq-dev/moq/pull/8247))

- `Server::accept` returns `Request<Conn>` instead of `Option<Request<Conn>>`; it never ends. Drop the `Some(..)` match.
- `accept_stream(stream, peer)` is `Request::handshake(stream, peer)`.
- `Conn` is an opaque stream instead of an enum with `Plain` and `Tls` variants; use it through `AsyncRead`/`AsyncWrite`.
- `Client` defaults to `Client<Conn>` instead of `Client<TcpStream>`.
- `moq_rtmp::rustls` is removed: depend on `rustls` directly to build the `ServerConfig` and `ClientConfig`.

### `moq_net::Path` has no lifetime

Entry points that took `impl moq_net::AsPath` take `impl Into<moq_net::Path>`: pass a `Path` or `&Path`, from `moq_net::Path::new(s)?` or `moq_net::Path::from_static`, since a string can be too long. See moq-net's migration for the rest.

### `Error` no longer converts from `anyhow::Error` ([#10687](https://github.com/moq-dev/moq/pull/10687))

`?` no longer turns an `anyhow::Error` into `moq_rtmp::Error`: map it yourself, for example `.map_err(|err| moq_rtmp::Error::Session(err.to_string()))`.

### Handshake cryptography uses rind

RTMP handshake HMAC-SHA256 uses rind.
The `tls` Cargo feature is removed: RTMPS is always built, and `default-features = false` no longer drops it.
moq-rtmp no longer turns on rustls' aws-lc-rs provider, so build the TLS configs you pass with an explicit provider, such as `rind_rustls::default_provider()` or `moq_tokio::tls::Listen::server_config`.
RTMP and RTMPS wire formats are unchanged.
