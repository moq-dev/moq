# Security scan: hardening

## Goal

The remaining findings of the 2026-12-15 security scan (`moq-20261215-012`), which need an additive API, a new documented limit, or a change of behavior, are fixed at their root cause.

## Plan

Each quest names the scan findings it closes, and they are independent unless they say otherwise. Start with [catalog limits](/quest/0.22.x/oss-scan/catalog-limits.md), which bounds the input of several others. The remaining non-GHSA hardening quests moved to `0.24` in the 2026-12-22 release audit.

Declined findings (decided 2026-12-22, maintainer, 0.22 release audit):
- `ANT-2026-1YO2GG55` (deleted `close-reason.md`): log noise only; newline and control escaping landed in [#13349](https://github.com/moq-dev/moq/pull/13349).
- `ANT-2026-ZICONT99` (deleted `ietf-timed-ids.md`): IETF `moq-transport`-only micro-optimization; declined per `AGENTS.md`.
- `ANT-2026-5Q7V6IW1`, `ANT-2026-KQJJY6OC` (deleted `ietf-wakes.md`): IETF `moq-transport`-only performance nits; declined per `AGENTS.md`.
- `ANT-2026-G7PLLQ0C` (deleted `kuic-bandwidth-probe.md`): low-ROI micro-optimization on bandwidth probe packet scan.
