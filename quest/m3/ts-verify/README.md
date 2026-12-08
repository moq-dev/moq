# Harden MPEG-TS software verification

## Goal

Close the major blind spots in MPEG-TS software testing so untrusted inputs, multi-clock/revision state machines, real SRT/GStreamer interoperability, and long-running semantic broadcasts are verified automatically in CI without relying solely on our own Python T-STD model.

Non-goals: buying physical broadcast IRDs or commercial analyzer licenses (decided 2026-12-01, software verification only).

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ invest in high-leverage software verification (expanded fuzzing, `proptest` state-machine tests, real `libsrt` + GStreamer differential checks, semantic `test/steady` soak, and missing `test/ts` harness arms) in `m4` (rejected: adding hardware IRD purchase / HIL rack quests; commercial T-STD probe quests).

Amended 2026-12-07 (maintainer, `/quest-plan` on [kodecs-mpegts](/quest/0.22.x-later/kodecs-mpegts.md)): ✅ pure-TS engine fuzzing and multi-clock/schedule `proptest` models migrated to [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220); this epic keeps MoQ-adapter fuzzing, `jitter.rs` proptests, and `libsrt`/GStreamer interop and soak checks.
