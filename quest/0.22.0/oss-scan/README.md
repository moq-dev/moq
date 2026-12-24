# Security scan: patch-safe fixes

## Goal

The patch-safe findings of the 2026-12-15 security scan (`moq-20261215-012`) are fixed at their root cause, the urgent ones are on `release`, and every advisory is published.

## Plan

Each quest names the scan findings it closes. A quest that links a private advisory has one more rule: its PR describes the rule being enforced, never what a peer could do without it.

Quests are independent unless they say otherwise. Four of them share `rs/kuic/src/connection/streams/state.rs`, and conflict least in this order: control queue, stream slots, datagram schedule, quiesce.

Declined findings (decided 2026-12-22, maintainer, 0.22 release audit):
- `ANT-2026-N2Y1SXGK` (deleted `open-make-room.md`): declined as a low-ROI micro-optimization on `make_room` (`rs/moq-net/src/transport/open.rs`) bounded by peer stream limits.
- `ANT-2026-1YO2GG55` (deleted `close-reason.md`): log noise only; newline and control escaping landed in [#13349](https://github.com/moq-dev/moq/pull/13349).
- `ANT-2026-ZICONT99` (deleted `ietf-timed-ids.md`): IETF `moq-transport`-only micro-optimization; declined per `AGENTS.md`.
- `ANT-2026-5Q7V6IW1`, `ANT-2026-KQJJY6OC` (deleted `ietf-wakes.md`): IETF `moq-transport`-only performance nits; declined per `AGENTS.md`.
- `ANT-2026-G7PLLQ0C` (deleted `kuic-bandwidth-probe.md`): low-ROI micro-optimization on bandwidth probe packet scan.
