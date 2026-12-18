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

Decided 2026-12-18 (maintainer, `/quest-run`): ✅ add the additive `tracks_peak`
field to the public stats `Presence` schema across Rust, JS stats frame, and
`moq-stats` aggregate (rejected: dropping it).
