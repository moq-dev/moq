# [S] Bisect moq-quic's wire_ack bench creep

## Goal

`moq-quic/wire` `wire_ack/packets_2048/ranges_16` and `ranges_128` either return to their `4fba5df` speed, fixed at the cause, or have a measured, accepted reason for the slowdown recorded in this epic's README. Either way, Nightly's `Rust shared bench targets` stops flagging them.

## Plan

Found by the Nightly triage of 2026-11-29. The current side has come out slower for three nights running: `ranges_16` +9.6%, +5%, +14.5% and `ranges_128` +7.5%, +6.5%, +18% on 11-27, 11-28, and 11-29. In absolute terms, `ranges_16` went from 109.6 µs at `4fba5df` to 133.6 µs at `3be969a376`, and `ranges_128` from 135.5 µs to 166.5 µs. A single build varies about 8% between runners, so this is creep, not one bad night.

Candidates touching the ACK path: [moq-dev/moq#9879](https://github.com/moq-dev/moq/pull/9879), [moq-dev/moq#9453](https://github.com/moq-dev/moq/pull/9453), [moq-dev/moq#9827](https://github.com/moq-dev/moq/pull/9827), and [moq-dev/moq#9712](https://github.com/moq-dev/moq/pull/9712). Wall time on a shared host varies by up to 30%, so bisect `4fba5df..3be969a376` by counting instructions on one pinned core, across the timed `deliver(pair, ack)` call only (each iteration's `queue`, `flush`, and `tick` run outside the timed span in `rs/moq-quic/benches/wire.rs`), as the 11-27 bisect in this epic's README did. The same night's `wire_decode/padded/packets_64` +11.4% swung both ways between builds and was dropped as noise, so this quest doesn't cover it.
