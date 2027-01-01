# [M] Remove metadata frame sizes and serve timing-only metadata from moq-transcode

## Goal

Remove frame sizes from the single metadata API across Rust (`moq-net`), JS (`@moq/net`), and bindings (`moq-ffi` + active wrappers `py/`, `cpp/`, `c/`; keeping `libmoq` synthesizing `moq_header.size` from payload until it retires), serve timing-only metadata from `moq-transcode` without starting the encoder or extending linger, resume payload from metadata by time rather than frame index, and make standby failover compare by time so a hung encoder still fails over while cold and lower-fps rungs work cleanly. Closes [#13046](https://github.com/moq-dev/moq/issues/13046).

Non-goals: flipping `moq-relay`'s `[kixel]` default to on ([lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md)), changing `moq-archive`'s stored frame tables (which retain sizes for ranged payload reads), or adding lazy HLS encoder demand ([hls-lazy-demand.md](/quest/0.23.x/hls-lazy-demand.md)).

## Plan

Decided 2026-12-24 (maintainer, on [#12405](https://github.com/moq-dev/moq/pull/12405)):
- ✅ Timing-only metadata is a firm part of `moq-lite-08-wip`, including the transcoder timing from [#12416](https://github.com/moq-dev/moq/pull/12416) (rejected: leaving it conditional, which drops [lazy HLS demand](/quest/0.23.x/hls-lazy-demand.md)).
- ✅ One metadata API without frame sizes (rejected: an optional size; a second `timestamps` API).
- ✅ A transcoded rendition's timing may repeat its source's frame times (on [#13606](https://github.com/moq-dev/moq/pull/13606); replaces the 2026-12-22 ruling on [#12416](https://github.com/moq-dev/moq/pull/12416) that they must match its own output one to one).

Split 2026-12-28 (`/quest-plan` parallelism audit) out of [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md): none of this metadata or transcoder work depends on `@kixel/net` JS or flipping `[kixel]` default on in `moq-relay`, so splitting it lets it run immediately after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) and [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) in parallel with [js-moq-over-kixel.md](/quest/0.23/kixel-net/js-moq-over-kixel.md) and [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md).

Steps:
- Remove frame sizes from the one metadata API in every language, readers and writers alike: `meta::Group::next_header`, `append_header`, `create_header`, and `write_header` in `moq-net`, their `@moq/net` mirrors, and `FrameHeader` in `moq-ffi` and its active wrappers (`py/`, `cpp/`, `c/`; keeping frozen `go/`, `swift/`, `kt/` compiling). Only `moq-hls` previously used sizes to guess pause markers, and [part windows](https://github.com/moq-dev/moq/pull/14725) ended that. `moq-archive` keeps sizes in its stored frame tables for ranged payload reads. `moq-lite-07` still sends exact sizes, so a relay answers a `lite-07` metadata subscription from payload (when upstream carries `lite-08` timing-only metadata). `libmoq` does the same to fill `moq_header.size`, since its C structs are frozen until [it retires](/quest/parked/c-retire.md).
- Serve timing from `moq-transcode`, from [#12416](https://github.com/moq-dev/moq/pull/12416): a rung's metadata repeats its source's group starts, frame times, and ends, and neither starts the encoder nor extends its linger. Update `drafts/draft-lcurley-moq-lite.md` Metadata section to state that a metadata frame's times only say how far the group has got. Where upstream carries timing-only metadata, a relay must not answer timing from a payload copy whose times may differ from the source's; older upstreams keep the payload fallback. Drop `#12416`'s `metadata::mirror`, which [#13408](https://github.com/moq-dev/moq/pull/13408) made unnecessary.
- Resume payload from metadata by time, never by frame index, since a rung may encode fewer frames than its source. Update the contracts that promise matching frames across `moq-net`, `@moq/net`, and `drafts/draft-lcurley-moq-lite.md`.
- Make standby failover compare by time too (`rattle/health_monitor` / `moq-net` and `@moq/net`):
  - A copy owes a reported frame only while its newest time is behind it.
  - Only payload counts as the serving identity's progress. A rival replaces it once every route of that identity has been silent for the budget, even if its timing advances, or a hung encoder would never fail over.
  - Until a track delivers its first frame, double the budget after each move, so an encoder slower to start than the 2 second default isn't moved forever.
  - Test a cold rung, a hung encoder, and a 30 fps rung of a 60 fps source.
- Mark the PR title `!`, document the breaking metadata API removal in PR `## Impact`, and run `just check`, `just drafts check`, and `just test interop --all`.

Public API: breaking in `moq-net`, `@moq/net`, and `moq-ffi` + active wrappers (metadata frame sizes removed; `libmoq` keeps `moq_header.size` via payload). Wire: timing-only metadata without frame sizes on `moq-lite-08-wip` and `kixel-00-wip` (updating `drafts/draft-lcurley-moq-lite.md` Metadata section).

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands `Mode::Timing` and `rattle/health_monitor` in `rs/moq-net`
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - lands redesigned `@moq/net` metadata surface before dropping frame sizes across Rust and JS together

## Closes

- [#13046](https://github.com/moq-dev/moq/issues/13046)

## Related

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - sibling `0.23` quest flipping `[kixel]` default on
- [Start a lazy HLS encoder only when a player fetches media](/quest/0.23.x/hls-lazy-demand.md) - builds directly on this quest's timing-only transcoder metadata
