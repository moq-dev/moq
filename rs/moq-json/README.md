# moq-json

[![crates.io](https://img.shields.io/crates/v/moq-json)](https://crates.io/crates/moq-json)
[![docs.rs](https://docs.rs/moq-json/badge.svg)](https://docs.rs/moq-json)

Use `snapshot` for a changing value, `stream` for an ordered log that fails on gaps,
and `window` for a sequence whose publisher retires old records.
Publish a snapshot on a fresh, untimed MoQ track.

```bash
cargo add moq-json moq-net
```

```rust
let mut status = moq_json::snapshot::Producer::new(track, Default::default());
status.update(&"ready", moq_net::Timestamp::unscaled(0))?;
let _finished = status.finish()?;
```

Await `next()` or `latest()`, or call the `poll_*` method behind each. Use `bench` only for
codec benchmarks.

[JSON tracks](https://doc.moq.dev/lib/rs/moq-json) · [API reference](https://docs.rs/moq-json) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-json/src/lib.rs)
