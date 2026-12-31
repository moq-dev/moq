<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/stats

Read traffic stats published by a [Media over QUIC](https://moq.dev/) embedder, the JavaScript counterpart of the Rust [`moq-stats`](https://docs.rs/moq-stats) consumer.
See [the stats format](https://doc.moq.dev/concept/stats) for what each track and counter means.

This private workspace package reads the single node-wide broadcast from
`moq-stats`. The broadcast exposes `totals.json`, bounded bucket runs, and
on-demand prefix rollups. Standalone relays expose aggregate metrics over HTTP.

```ts
import type { Broadcast, Origin } from "@moq/net";
import * as Stats from "@moq/stats";

// `origin` is a connection's origin (connect with moq-lite-07 or newer, which lists tracks).
async function nodes(origin: Origin.Reader) {
	const nodes = new Stats.Nodes(origin);
	for (let event = await nodes.next(); event; event = await nodes.next()) {
		// Follow `event.path` with `origin.follow(event.path)` while `event.active`.
		console.log(event.node, event.active);
	}
}

// `broadcast` is one node's stats broadcast, such as `origin.follow(path).active`'s value.
async function traffic(broadcast: Broadcast.Consumer) {
	// The overflow bucket. Use a discovered bucket name for an admitted leading-path bucket.
	const bucket = new Stats.Consumer(broadcast).bucket("");
	for (let update = await bucket.next(); update; update = await bucket.next()) {
		if (update.kind === "frame") console.log(update.frame.epoch, update.frame.tiers[""]?.paths);
	}
}
```

A bucket run's `epoch` changes whenever its counters restart from zero, so start a fresh rate series on a new one.
