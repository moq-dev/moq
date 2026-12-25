# [M] Subscribe and play a media track in one step

## Goal

`moq_mux::container::Consumer::subscribe` and `moq_mux::source::Binding::media` subscribe to a track and build its reader from one `Delivery`, so a caller can't subscribe at one delay and play at another, or apply the decoder warmup on one side only. `container::Playout` is gone.

Non-goals: wire changes; changing the `moq-ffi`, `libmoq`, or language binding surface; a `Consumer` phase enum, dropped on 2026-12-25 with the spike's piece 1b.

## Plan

Decided 2026-12-25 (maintainer, on the closed spike [moq-dev/moq#13991](https://github.com/moq-dev/moq/pull/13991)): ✅ keep piece 2, revised: `Consumer::subscribe`, `Binding::media`, and a cloneable `Wire`, built on the `Delivery` that [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md) introduces (rejected: leaving the two-step `Playout`; the spike's `Delivery`, which still wrapped `Delay`).

- Extend `Delivery { max_delay, order }` with what the spike showed one-step subscribe needs, since it leaves no built range to chain on:
  - `warmup`: how far before the start the decoder needs media, capped at `DELAY_MAX`.
  - `ranges`: the spans to read, carrying each range's priority and end. Unset reads the one range `max_delay` and `order` describe. A caller's range keeps its own order, the rule `remove-wire-min-age` sets.
  - `edge`: whether subscribing also waits for the live edge to be known.
- `Consumer::subscribe(&track, format, delivery)` returns a pollable `kio::Task`, not an `async fn`: `moq-audio` opens a sibling timing subscription in the same step.
- `Binding::media(&name, format, delivery)` does the same through a binding, which may retry the open. It needs `Clone` on `hang::Wire` and `fmp4::Wire`. `libmoq`, `moq-ffi`, `moq-video`, and `moq-watch` use it; `moq-gst` holds a bare `track::Consumer`.
- Keep `Delivery::subscription()` for a sibling reader of the same groups, and `Consumer::new(subscriber, format)`, which reads its delay from the subscription.
- `Consumer::info` and `Consumer::control` return `Option`, since the reader drops its subscription when it ends.
- `ExportSource` keeps `Consumer::new`: it joins and skips at different delays on purpose.

The spike (`refs/pull/13991/head`) added about 80 code lines to `consumer.rs` and removed 19 from callers. Its value is the misuse it rules out, not size.

Verify:

- One `Delivery` drives both the subscription and the skip threshold, warmup included.
- `Binding::media` retries on a provisional pin that moves.
- With `edge` set, the "delay exceeds max age" error in `moq-audio` and `moq-video` arrives after the live-edge wait. Cover it, and say so in the PR's Impact.
- Run `just check` and `just test interop --all`.

Public API: breaking in `moq-mux` (`Playout` removed; `Consumer::info` and `control` return `Option`; adds `Delivery` fields, `Subscribing`, `Consumer::subscribe`, and `Binding::media`). Wire: none.

## Required

- [Replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - settles the `Delivery` type this builds on

## Related

- [Hold Producer group state in one phase enum](/quest/0.22.x/mux-producer-phase-enum.md) - the spike's kept `Producer` piece
