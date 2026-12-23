# Security scan: patch-safe fixes

## Goal

The patch-safe findings of the 2026-12-15 security scan (`moq-20261215-012`) are fixed at their root cause, the urgent ones are on `release`, and every advisory is published.

## Plan

Each quest names the scan findings it closes. Quests that link a private advisory follow the same rule as the [urgent fixes](/quest/0/oss-scan/README.md): the PR describes the rule being enforced, never what a peer could do without it.

Quests are independent unless they say otherwise. Four of them share `rs/kuic/src/connection/streams/state.rs`, and conflict least in this order: control queue, stream slots, datagram schedule, quiesce.

Declined findings (decided 2026-12-22, maintainer, 0.22 release audit):
- `ANT-2026-N2Y1SXGK` (deleted `open-make-room.md`): declined as a low-ROI micro-optimization on `make_room` (`rs/moq-net/src/transport/open.rs`) bounded by peer stream limits.
