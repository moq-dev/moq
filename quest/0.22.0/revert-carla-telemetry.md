# [S] Revert #14433 (CARLA telemetry singleton) and freeze demo/carla in-repo

## Goal

Revert `#14433` (`193aa14570`, +277 LOC global singleton `capture_publish_correlator` + closure-leaking `BridgeStream` latency correlation in `demo/carla`) and mark `demo/carla/README.md` frozen against new in-repo features/hardening until `/quest/0.23/remove-demo-carla.md` migrates and deletes it in `0.23`.

Non-goals: deleting `demo/carla` immediately (tracked in `/quest/0.23/remove-demo-carla.md`) or adding new `demo/carla` features/hardening quests.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14433`, freeze `demo/carla` in-repo (no new hardening/feature quests), and plan moving/deleting `demo/carla` out to `moq-dev/carla` in `0.23` (rejected: immediate deletion; keeping `demo/carla` active in-repo).

Steps:

1. **Revert `193aa14570` (`#14433`)**:
   - Remove `capture_publish_correlator`, `_latency_lock`, and latency telemetry hooks across `demo/carla/sim/moq_carla_sim/{world,bridge,runtime}.py` and their tests, resolving the minor overlap with `#14493` (`ea07ca54c7`) cleanly (keep `#14493`'s startup bounds and teardown hardening intact).
   - Do not restore the deleted quest file.
2. **Add a concise freeze note in `demo/carla/README.md`**:
   - State that `demo/carla` is frozen in `moq` ahead of moving to `moq-dev/carla` (no new features or SRE hardening PRs here).

Validation:

- Run `just carla check` (or scoped Python/Rust checks for `demo/carla`), `just check`, and `quest gate just ci`.

Public API: none. Wire: none.

## Related

- [Move and remove demo/carla from moq in 0.23](/quest/0.23/remove-demo-carla.md) - removes `demo/carla` from this repository in `0.23`
