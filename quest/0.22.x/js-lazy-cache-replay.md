# [S] Avoid replaying the whole JS track cache for latest-only subscribers

## Goal

`Producer.#addSink` (`js/net/src/track.ts`) stops eagerly mirroring every retained group in `this.#cache` when a latest-only subscriber joins, cutting O(retained x joined) join latency (measured 78 ms for 32 joiners at 1,024 retained groups) while preserving exact behavior if the subscriber later widens into history.

Non-goals: changing public `@moq/net` APIs or wire protocols.

## Plan

Tracked in [moq-dev/moq#10265](https://github.com/moq-dev/moq/issues/10265).

Today `Producer.#addSink` unconditionally loops over `this.#cache` calling `#mirror(entry, sink)` (allocating a mirror, timeline entry, and `readable().then(...)` callback per cached group) even for a default live subscriber that only wants the latest group.

Steps:
- Record the baseline on `js/net/bench/refresh.ts` swept across retained groups and joiners.
- Mirror only groups relevant to the sink's initial range on `#addSink`, materializing older cached mirrors lazily on `update()` if the subscriber widens into history (preserving expiry, late-group, and historical-subscriber semantics).
- Measure before/after on `js/net/bench/refresh.ts` and add unit tests covering latest-only join followed by widening into retained history.

Public API: none. Wire: none.

## Closes

- [#10265](https://github.com/moq-dev/moq/issues/10265)
