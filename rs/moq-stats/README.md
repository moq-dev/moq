# moq-stats

[![crates.io](https://img.shields.io/crates/v/moq-stats)](https://crates.io/crates/moq-stats)
[![docs.rs](https://docs.rs/moq-stats/badge.svg)](https://docs.rs/moq-stats)

Publish a node’s traffic counters as JSON tracks under `.stats`, or read another
node’s counters with `Consumer`. Start a publisher on an origin producer.

```bash
cargo add moq-stats --features async
cargo add moq-net --features async
cargo add tokio --features macros,rt-multi-thread
```

```rust
let config = moq_stats::produce::Config::new(origin);
let (producer, publisher) = moq_stats::Producer::new(config)?;
tokio::spawn(publisher.run());
let registry = producer.registry();
```

Use the registry to instrument sessions. Keep `producer` alive until you call
`producer.finish()` or drop the last handle. The opt-in `async` feature adds
`Publisher::run` and awaitable readers to the default poll API. The `bench`
feature exposes the producer tick for benchmarks.

[Traffic statistics](https://doc.moq.dev/concept/stats) · [API reference](https://docs.rs/moq-stats) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-stats/src/lib.rs)
