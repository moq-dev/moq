# [S] Report the peak of listed tracks a session holds

## Goal

Operators sizing `session::Limits::tracks` (relay `limits.{client,peer}.tracks`) can
read how close each session's TRACKS listings came to it, as `announces_peak` and
`subscriptions_peak` do for their caps. Not here: changing any cap.

## Plan

Found in [moq-dev/moq#11556](https://github.com/moq-dev/moq/pull/11556), which gave
listed tracks their own `tracks` cap. Until then every listed track took an
`announces` slot, so `announces_peak` counted them; now the `tracks` slots
(`rs/moq-net/src/lite/session.rs`, `rs/moq-net/src/ietf/session.rs`) report no peak,
and `doc/bin/relay/config.md` tells operators to check headroom with the peak
counters.

- Add `stats::Cap::Tracks` and a `tracks_peak` field on `stats::Presence`, fed by
  `Slots::with_stats` on both sessions' `tracks` slots.
- Mirror it in `js/stats/src/frame.ts` and `rs/moq-stats/src/aggregate.rs` (max, like
  the other peaks), keeping older frames readable through a serde default.

## Waiting

- Maintainer: add a `tracks_peak` field to the public stats `Presence` schema (Rust,
  JS stats frame, moq-stats aggregate) so the new `tracks` cap has headroom telemetry?
  - Add `tracks_peak` (Recommended) - one additive field, the same shape as the two
    existing peaks, and the only way to size `tracks` from data
  - Drop it - operators size `tracks` blind or from `TOO_MANY_REQUESTS` listing resets
