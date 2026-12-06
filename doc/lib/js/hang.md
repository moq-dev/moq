---
title: "@moq/hang"
description: The media layer in TypeScript
---

# @moq/hang

[![npm](https://img.shields.io/npm/v/@moq/hang)](https://www.npmjs.com/package/@moq/hang)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/hang)

The [hang media format](/concept/hang) as TypeScript types and codecs, shared
by [`@moq/watch`](/lib/js/watch) and [`@moq/publish`](/lib/js/publish).

- **Catalog**: zod schemas for the root, renditions, data tracks, includes, and `sync`. The root is a loose object, so `z.extend(Catalog.RootSchema, { yourSection })` adds your own. `Catalog.watch(broadcast, { delay })` iterates validated catalog updates, each with the media timestamp it takes effect at: the newest only, or with a `delay`, every update a reader that far behind the live edge may still need. Parsing throws `Catalog.UnsupportedVersion` on a catalog that needs a newer moq-hang draft; an entry that needs one is skipped instead, and `Catalog.skipped(root)` lists it. `Catalog.Audio.ranked(renditions)` and `Catalog.Video.ranked(renditions)` order renditions best first, with enabled renditions ahead; `<moq-watch>` uses the video order.
- **Containers**: `Container.Legacy` producer/consumer, `Container.Loc` (its `Format` plus single-frame `encode`/`decode`), and separate `@moq/hang/cmaf` decoding. Import the CMAF module only when reading fMP4.
- **Codec helpers**: `Catalog.Aac`, `Catalog.Opus`, and `Catalog.Hex` read and build the codec fields a catalog carries, plus priority and latency math. `@moq/hang` loads no WebCodecs polyfill and touches no browser global: `@moq/watch` and `@moq/publish` load the libav fallback ([`@moq/libav`](/lib/js/api/libav)) themselves, and a custom player without native WebCodecs audio installs `@moq/libav` with `@kixelated/libavjs-webcodecs-polyfill` and calls its `load({ LibAV, polyfill: true })`. That polyfill decodes Opus as configured but refuses every `mp4a` codec string, so configure an AAC decoder (where `Catalog.Aac.objectType(codec)` is defined) with `codec: { libavjs: { codec: "aac" } }` instead, through the polyfill module's own `AudioDecoder`, whose config type accepts that object where the DOM's does not.

```ts
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
```

Most apps never import it directly; the elements and `Broadcast` classes in
the watch and publish packages do. Reach for it when hand-rolling a catalog
or building a custom player.

## Wall clock

A catalog's `sync` section may carry a `clock` that maps PTS zero to wall time.
`Catalog.wallClockTime(clock, pts, ptsTimescale)` turns a frame's timestamp
into a `@moq/clock` `Wall` (`new Date(wall.asUnixMillis())` for a `Date`). It takes integer ticks at a timescale, so pass a frame's
`Duration` timestamp as whole microseconds with `1_000_000`.

```ts
for await (const { value: root } of Catalog.watch(broadcast)) {
	const clock = root.sync?.clock;
	if (!clock) continue; // the publisher exposes no clock
	// `frame` comes from your own `Container.Legacy` consumer.
	const captured = Catalog.wallClockTime(clock, Math.floor(frame.timestamp.asMicros()), 1_000_000);
}
```

The mapping is fixed for the life of the broadcast and does not need an
`archive`. It says where PTS zero was on the publisher's clock, never whether
the viewer's clock agrees. A lone `<moq-watch>` never reads it and stays
arrival-based. Inside a [`<moq-sync>`](/lib/js/watch#playing-in-step), several
`<moq-watch>` on one page compare their broadcasts' clocks with each other to
play the same capture instant, so a wrong clock moves or drops that tile there.
Lining different viewers up on wall time is still the application's job and
needs clocks it already knows are synchronized.
