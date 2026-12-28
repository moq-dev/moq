# [S] Fix zero-linger playback finish race in moq play --output-*

## Goal

`moq play --output-*` reliably exits after draining queued audio and video when a publisher finishes its broadcast and disconnects immediately (zero linger), eliminating the hang observed in `metrics_name_a_peer_that_left`, verified by a deterministic unit/simulated-clock test with no sleeps or raised timeouts.

Non-goals: raising test timeouts, adding publisher linger to `metrics_name_a_peer_that_left`, or migrating all `moq-cli` tests to strict `vango test` (tracked separately).

## Plan

Decided 2026-12-28 (triage, `/quest-import`): ✅ fix the root-cause completion race in `rs/moq-cli/src/play/file.rs` (`Presenting::run` / `finishes`) so clean broadcast completion is never missed when a publisher disconnects immediately, and cover it with a deterministic test (rejected: raising the test timeout or adding linger, which masks a real CLI hang).

### Root cause

- `rs/moq-cli/src/integration/files.rs:145-182, 370-374`: `metrics_name_a_peer_that_left` (added in `facecc2e84` / [#14762](https://github.com/moq-dev/moq/pull/14762)) runs `round_trip(None, None, &audio, Duration::ZERO)`, where the publisher finishes and closes immediately.
- `rs/moq-cli/src/play/file.rs:459-475, 564-578`: `Presenting::run` spawns `finishes(online.clone(), feedback.format)` only when `player.changed()` observes `moq_watch::Status::Online`, opens a second `moq_mux::catalog::Consumer`, and only breaks on `moq_watch::Status::Offline` when `finished == true`. Meanwhile `moq_watch::Status::Offline.is_over()` is `false` (`rs/moq-watch/src/player.rs:181-199`) and `spawn_moq` (`rs/moq-cli/src/main.rs:845`) keeps reconnecting.
- Two races cause `Presenting::run` to hang forever under host scheduling pressure:
  1. `finishes` opens its second catalog subscription too late and races connection teardown, returning `false` instead of `true`.
  2. `player.changed()` coalesces `Online -> Offline` before `Presenting::run` wakes to observe `Online`, so `finishes` is never spawned for that identity.

### Changes

1. **Eliminate the catalog-finish race**:
   - Stop relying on a late, separately spawned second `moq_mux::catalog::Consumer` in `rs/moq-cli/src/play/file.rs:459-475, 564-578` and stop missing coalesced `Online -> Offline` transitions. Derive clean publisher completion from the player's own observed catalog/track finish state (keeping the implementation internal to `moq-cli` or strictly additive if a small `moq_watch::Player` / `Online` accessor is clearly cleaner under `0.22.0`).
   - Audit the rest of `Presenting::run` and `Presenting::drain` (`rs/moq-cli/src/play/file.rs:450-550`) to confirm no second drain/wake hang remains when audio/video queues empty before or after the status transition.
2. **Deterministic regression coverage**:
   - Add deterministic unit/simulated-clock tests in `rs/moq-cli/src/play/file/test.rs` exercising both failure modes: (a) publisher finishes its catalog and drops transport immediately before a late subscriber could attach, and (b) `Online -> Offline` coalescing before `Presenting::run` polls `player.changed()`.
   - Run `just check` and re-run `metrics_name_a_peer_that_left`.

Public API: none (keep internal to `moq-cli` or strictly additive in `moq-watch` under `0.22.0`). Wire: none.

## Closes

- [#14817](https://github.com/moq-dev/moq/issues/14817)

## Related

- [CLI tests stop waiting on real time](/quest/0.24/strict-tests/cli.md) - broader migration of `moq-cli` tests to strict `vango test`
