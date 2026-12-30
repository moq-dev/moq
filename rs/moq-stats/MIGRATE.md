# Migrating moq-stats

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

Pass a full `moq_net::stats::Registry` to `produce::Config::new(origin, registry)`.
Set `with_exclude` on the registry config before construction to cover the
publisher's nonempty prefix. The producer now holds the whole node's view.
The old `registry` field and `with_registry` setter are gone. Use a registry
directly in place of `Producer::disabled` or `Producer::from_registry`.

Use one publisher per registry because reporting prunes retired entries.
Give simultaneous processes distinct node names instead of `Publisher::hold`.
The `_relay` feature and `produce::Hold` are gone. See the
[relay example](https://doc.moq.dev/concept/stats#relay-broadcasts) for final writes.

## 0.2 -> 0.22

### The stats broadcast is one per node, with totals, presence, prefix, and bucket tracks ([#6428](https://github.com/moq-dev/moq/pull/6428), [#7046](https://github.com/moq-dev/moq/pull/7046), [#5731](https://github.com/moq-dev/moq/pull/5731), [#8340](https://github.com/moq-dev/moq/pull/8340), [#7769](https://github.com/moq-dev/moq/pull/7769), [#9919](https://github.com/moq-dev/moq/pull/9919))

The stats wire layout and the readers that follow it are replaced. The full contract is at
<https://doc.moq.dev/concept/stats>.

Wire:

- Each node publishes one broadcast, `<prefix>/node/<node>`, at any `depth`. Depth groups no
  longer announce their own `<prefix>/<group>/node/<node>` broadcasts: each bucket of leading
  path segments is a track on the node's broadcast, `[<bucket>/]bucket.<epoch>.json`, found
  through the broadcast's track listing. A bucket returning after its `linger` is a new track
  with a new `epoch`, counted from zero. Each announcement of the node broadcast carries a fresh
  identity, so a restarted node is a new broadcast at the same path.
- The per-tier `[<tier>/]publisher.json`, `[<tier>/]subscriber.json`, and
  `[<tier>/]sessions.json` tracks are gone. `totals.json` carries each tier's totals keyed by
  tier label (`""` for the default tier); `<label>/presence.json` and `<path>/prefix.json` are
  served on request.
- Sessions are keyed by the grant's stats label, not the auth root.
- The `.json.z` siblings are gone: every stats track is one track carrying compressed
  `moq_json::snapshot` groups, and moq-net hands readers plain frames.
- Traffic and presence JSON drop the old duplicate spellings (`announced`,
  `announced_closed`, `broadcasts`, `broadcasts_closed`, `subscriptions`,
  `subscriptions_closed`, `sessions`, `sessions_closed`); read `announces_*`, `broadcasts_*`,
  `subscriptions_*`, and `sessions_*` (`_started` / `_ended`), which 0.2.26 also wrote
  ([#8922](https://github.com/moq-dev/moq/pull/8922)).

Rust API:

- Removed: `traffic_track`, `sessions_track`, `COMPRESSED_SUFFIX`, `NodePath`, `TrafficFrame`,
  `SessionsFrame`, `consume::Config`, `Consumer::{traffic, sessions}`,
  `consume::{Traffic, Sessions}`, `aggregate::Consumer::{traffic, sessions}`,
  `aggregate::{TrafficConsumer, SessionsConsumer}`, and
  `aggregate::Config::{depth, with_depth, compression, with_compression}`.
- New readers: `consume::Consumer::{totals, presence, prefix}` and
  `aggregate::Consumer::{totals, bucket, presence, prefix}`, yielding `TotalsFrame`,
  `PresenceFrame`, `PrefixFrame`, and (for `bucket`) each tier's `Bucket`. Track names:
  `TOTALS_TRACK` (a `&'static str`), `presence_track(label)`, `prefix_track(path)`,
  `bucket_track(bucket, &epoch)`, and `parse_bucket_track(name)`.
- `consume::Consumer::new(broadcast)` takes no config.
- `parse_node_path(prefix, path)` drops `depth` and returns the node as `Option<Path>`.
- `aggregate::Config` gains `grace` (`with_grace`, default 10 minutes), how long a departed
  node's traffic waits to return.

```rust
// 0.2.26
let consumer = moq_stats::Consumer::new(broadcast, moq_stats::consume::Config::new());
let mut traffic = consumer.traffic(&Tier::default(), Role::Publisher).await?;
while let Some(frame) = traffic.next().await? {
	for (path, egress) in frame { /* ... */ }
}

// 0.22, with features = ["async"]
let consumer = moq_stats::Consumer::new(broadcast);
let mut totals = consumer.totals()?;
while let Some(frame) = totals.next().await? {
	let egress = frame.get("").map(|tier| tier.publisher); // default tier
}

// Per-path traffic: read a bucket across every node.
let stats = moq_stats::aggregate::Consumer::new(origin, moq_stats::aggregate::Config::new())?;
let mut bucket = stats.bucket(moq_net::Path::empty());
while let Some(tiers) = bucket.next().await? {
	if let Some(tier) = tiers.get("") {
		for (path, usage) in &tier.paths { /* usage.publisher, usage.subscriber */ }
	}
}
```

### `Producer::new` returns a `Publisher` to run, and validates its config ([#7360](https://github.com/moq-dev/moq/pull/7360), [#9874](https://github.com/moq-dev/moq/pull/9874), [#9919](https://github.com/moq-dev/moq/pull/9919), [#9800](https://github.com/moq-dev/moq/pull/9800), [#9961](https://github.com/moq-dev/moq/pull/9961), [#10686](https://github.com/moq-dev/moq/pull/10686))

`Producer::new(config)` no longer spawns the publish task. It returns
`moq_stats::Result<(Producer, Publisher)>`; spawn `publisher.run()` (with the `async` feature)
or drive `publisher.poll_run(waiter)` on your runtime. It fails with `Error::ShortInterval` for an
`interval` under 1 ms and `Error::InvalidPrefix` for a prefix that is not a valid broadcast path,
instead of panicking. `aggregate::Consumer::new(origin, config)` likewise returns
`moq_stats::Result<Consumer>`, failing with `Error::ZeroGrace` for a zero `grace`.

`produce::Config::prefix` is a `moq_net::Prefix`, and `with_prefix` takes one, so a prefix
holding `*` is refused when parsed, and an empty one fails `Producer::new` with
`Error::EmptyPrefix`. `produce::Config::node` is an `Option<moq_net::Path>`.
`produce::Config::new(origin)` takes the origin it publishes into; `with_origin` and `Default` are
removed. Use `Producer::disabled()` for a producer that publishes nothing, such as when stats are off.

```rust
let config = moq_stats::produce::Config::new(origin)
	.with_prefix(".stats".parse()?);
let (producer, publisher) = moq_stats::Producer::new(config)?;
tokio::spawn(publisher.run());
```

### Async wrappers are opt-in

Enable the `async` Cargo feature to await the readers' `next` and `Publisher::run`:
`moq-stats = { version = "...", features = ["async"] }`, also with
`default-features = false`. Without it, drive `poll_next` and `Publisher::poll_run`.

`consume::Consumer::{totals, presence, prefix}` return their reader at once instead of
awaiting the subscription handshake, as `traffic` and `sessions` did: drop the `.await`.
The handshake finishes on the reader's first `next`, which fails with its error.

### moq-stats re-exports nothing from `moq_net::stats` ([#8298](https://github.com/moq-dev/moq/pull/8298), [#8247](https://github.com/moq-dev/moq/pull/8247))

`moq_stats::{Handle, Presence, Registry, Role, Tier, Traffic}` are gone. Import them from
`moq_net::stats`, adding `moq-net` as a dependency if you relied on moq-stats alone.

### `moq_net::Path` has no lifetime

Functions that took `impl AsPath` take `impl Into<Path>`, so pass a `Path` rather than a
string, and fields and returns that were `PathOwned` are `moq_net::Path`, except
`produce::Config::prefix`, which is a `moq_net::Prefix` (above). See moq-net's migration
for the rest.
