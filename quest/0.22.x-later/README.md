# 0.22.x-later: second-wave additive, scale, and hardening

## Goal

Wave 2 patch-safe work for the `0.22.x` line (no public API breaks and no wire
changes): next-horizon downstream features (`moq.pro` `m3` QoS, stats, one-port,
`io_uring` demux, rate caps, and archive HLS; `kixel.ai` `m2` NAT punch,
peripherals, desktop capture, and unpublished `moq-e2ee`), plus active
correctness, formal verification, fuzzing, simulation, UX quality, agent
guardrails, signal-only flake tracking, CI cost, and relay/transport performance.

## Plan

Runs immediately after `0.22.x` while `version.json` `phase = "additive"`, so
scale, telemetry, and hardening ship in `0.22.x` patch releases before breaking
work opens in `0.23.0`.

Place a quest here when it is patch-safe (no public API break and no wire
change), ranks behind Wave 1 `0.22.x` priorities, and has no `Required`
prerequisite in a later milestone. Retire this milestone with `quest rm` when
empty.
