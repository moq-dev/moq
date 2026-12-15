# [S] Default Interval missed-tick behavior to Delay in kio and @moq/clock

## Goal

`kio::clock::Interval` and `@moq/clock`'s `Interval` default `MissedTickBehavior` to `Delay` instead of `Burst`, preventing catch-up tick storms after stalls or browser background-tab throttling while keeping `Burst` and `Skip` selectable via `set_missed_tick_behavior` / `setMissedTickBehavior`.

Non-goals: removing `MissedTickBehavior::Burst` or `MissedTickBehavior::Skip`, or changing `Effect.interval` in `@moq/signals` (which already uses `Delay` semantics).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Flip `Interval` default from `Burst` to `Delay` in both `kio` and `@moq/clock` in `0.23` (rejected: `Skip`; keeping `Burst` for Tokio parity).

Steps:
- `rs/kio/src/clock/timer.rs`: move `#[default]` on `MissedTickBehavior` from `Burst` to `Delay`, and update doc comments and unit tests (`rs/kio/src/clock/sim.rs`).
- `js/clock/src/timer.ts`: change `#missed` default from `MissedTickBehavior.Burst` to `MissedTickBehavior.Delay`, and update doc comments and `js/clock/src/index.test.ts`.
- Remove now-redundant `.set_missed_tick_behavior(MissedTickBehavior::Delay)` calls across the workspace (`rs/kio/src/clock/runtime.rs`, `rs/qmux/src/transport/websocket.rs`, `rs/moq-stats/src/produce.rs`, `rs/moq-cli/`, `rs/moq-bench/`), keeping explicit `Skip` and `Burst` callers intact.
- Mark PR with `!` and document the breaking default change under `## Impact` for `MIGRATE.md`. Note `kio` is in the off-minor `kio` version group (`version.json` `groups.rust.kio`), so the breaking cut advances it with `just version --group kio <minor>`.

Public API: breaking behavioral default change in `kio` (`MissedTickBehavior::default()`) and `@moq/clock` (`Interval`). Wire: none.
