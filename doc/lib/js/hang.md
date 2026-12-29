---
title: "@moq/hang"
description: Media catalog schemas and containers in TypeScript
---

# @moq/hang

[![npm](https://img.shields.io/npm/v/@moq/hang)](https://www.npmjs.com/package/@moq/hang)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/hang)

TypeScript schemas and container codecs for the [hang media format](/concept/hang), shared by [`@moq/watch`](/lib/js/watch) and [`@moq/publish`](/lib/js/publish). Most apps use those higher-level packages directly; import `@moq/hang` when building a custom player or hand-rolling catalogs.

```ts
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
```

- **Catalog**: opaque `zod/mini` schemas (`Catalog.RootSchema`, and `Catalog.extend({ ... })` taking `zod/mini` schemas to validate custom root sections; use `.parse()`/`.safeParse()`, not classic Zod combinators like `.extend()`/`.shape`), live watching (`Catalog.watch(broadcast, { delay })`), and rendition ranking (`Catalog.Video.ranked`, `Catalog.Audio.ranked`).
- **Containers**: `Container.Legacy`, `Container.Loc`, `Container.Cts`, `Container.Raw`, and optional `@moq/hang/cmaf` for fMP4 decoding.
- **Codec & telemetry helpers**: `Catalog.Aac`, `Catalog.Opus`, `Catalog.Hex`, plus `Health`, `Stats`, `Report`, and `Thumbnail`.

## Wall clock

If a catalog publishes `sync.clock`, convert frame presentation timestamps to wall time (`@moq/clock` `Wall`) with `Catalog.wallClockTime`:

```ts
for await (const { value: root } of Catalog.watch(broadcast)) {
	const clock = root.sync?.clock;
	if (!clock) continue; // the publisher exposes no clock
	// `frame` comes from your own `Container.Legacy` consumer.
	const captured = Catalog.wallClockTime(clock, Math.floor(frame.timestamp.asMicros()), 1_000_000);
}
```

To align live broadcasts on the same page, pass a shared [`Watch.Timeline`](/lib/js/watch#playing-in-step) to their players. Each uses its own catalog clock to place its frames.
