# Migrating moq-srt

How to update your code for each breaking change, newest first.

## 0.3 -> 0.22

### Requests and the client take option structs ([#8268](https://github.com/moq-dev/moq/pull/8268), [#8299](https://github.com/moq-dev/moq/pull/8299), [#8949](https://github.com/moq-dev/moq/pull/8949), [#9930](https://github.com/moq-dev/moq/pull/9930))

| Before | After |
| --- | --- |
| `Server::bind(addr, latency)` | `Server::bind(addr, config)`, with `config.latency` set on `Config::default()` (500 ms) |
| `Request::Subscribe(Subscribe)` | `Request::Play(Play)` |
| `publish.with_max_age(..).with_bandwidth(..).with_program(..).accept(&origin, path)` | `publish.accept(Import::new(&origin, path))`, setting `import.ingest.{max_age, bandwidth, linger}` and `import.program` |
| `subscribe.accept(&origin, path)` | `play.accept(Export::new(&origin, path))` |
| `Client::new(addr, resource).with_latency(l)` | `Client::new(addr, resource, config)?`, which refuses a resource containing `,` or `=` |
| `client.with_max_age(..).with_bandwidth(..).with_program(..).pull(&origin, path)` | `client.pull(Import::new(&origin, path))` |
| `client.publish(&origin, path)` | `client.publish(Export::new(&origin, path))` |
| `moq_srt::dial::Client` | `moq_srt::Client` |
| `Client::addr`, `Client::resource` fields | private |

`Ingest::max_age` defaults to `hang::container::MAX_AGE` (30 s); `None` sets no publisher limit.
An ingest whose stream ends cleanly keeps its finished broadcast up for `Ingest::linger` (default 30 s) before `Publish::accept` or `Client::pull` resolves; drop the future to close it early.
A socket or demux error still closes it at once.
An egress ends when its publisher does unless `Export::follow` waits for the same identity, or `Export::stitch` follows a replacement as a program switch.

### `run` and `Config` are removed

`run`, the listener `Config`, and `Error::ListenerClosed` are gone.
Loop on `Server::accept` and accept or reject each `Request` yourself, as the crate docs show.
`Config::latency` is `moq_srt::Config::latency`, passed to `Server::bind`; `Config::max_age` and `Config::program` are `Import::ingest.max_age` and `Import::program`.
To keep the first publisher on a path, track the paths you accepted and reject a second publish to one of them.

### `moq_net::Path` has no lifetime

Entry points that took `impl moq_net::AsPath` take `impl Into<moq_net::Path>`: pass a `Path` or `&Path`, from `moq_net::Path::new(s)?` or `moq_net::Path::from_static`, since a string can be too long. See moq-net's migration for the rest.

### Egress runs at least one second behind (#5553)

SRT egress delays the TS export by the SRT latency or 1 s, whichever is longer, and the send-ahead now comes out of that budget.
A feed whose video HRD buffer declares a longer delay stops, naming the delay it needs.
