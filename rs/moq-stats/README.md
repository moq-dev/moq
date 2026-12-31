# moq-stats

[![crates.io](https://img.shields.io/crates/v/moq-stats)](https://crates.io/crates/moq-stats)
[![docs.rs](https://docs.rs/moq-stats/badge.svg)](https://docs.rs/moq-stats)

Publish a node’s traffic counters as one node-wide broadcast of JSON tracks under
`.stats`, or read another node’s counters with `Consumer`. The broadcast contains
`totals.json`, bounded `[<bucket>/]bucket.<epoch>.json` runs, and on-demand
`[<path>/]prefix.json` rollups. Start a publisher on an origin producer.

```bash
cargo add moq-stats moq-net
cargo add tokio --features macros,rt-multi-thread
```

```rust
let settings = moq_net::stats::Config::new()
    .with_exclude(".stats".parse()?)
    .with_bucket_depth(1)
    .with_max_buckets(256)
    .with_max_rows(65_536);
let registry = moq_net::stats::Registry::new(settings);
let config = moq_stats::produce::Config::new(origin, registry.clone());
let (producer, publisher) = moq_stats::Producer::new(config)?;
let publishing = tokio::spawn(publisher.run());
```

Use the registry to instrument sessions. The publisher must be the only
drainer of this registry. Call `producer.finish()` and await `publishing` to
flush the final counters. On shared origins, protect the prefix with grants.
Metering exclusions alone do not prevent clients from publishing there.
`bucket_depth`, `max_buckets`, `max_rows`, and `max_entries_per_prefix` are
shared registry bounds. Rows that exceed a bound roll up to an admitted prefix
or the built-in overflow bucket, and the registry reports an overflow counter.
The `bench` feature exposes the
producer tick for benchmarks.

[Traffic statistics](https://doc.moq.dev/concept/stats) · [API reference](https://docs.rs/moq-stats) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-stats/src/lib.rs)
