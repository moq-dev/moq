# [XS] Make moq-audio bus retention configurable on bus::Config

## Goal

Add `pub retention: Duration` (defaulting to `200 ms`, capped at a new `pub const MAX_RETENTION: Duration`, validated in `Bus::new` alongside `MAX_DELAY` and `MAX_STRETCH`) to `#[non_exhaustive]` `moq_audio::bus::Config`, keeping `Reader::poll_read` and `Block::position` skip reporting unchanged so encoders can ride out a `REACH` catch-up burst plus several ticks without losing audio while monitors keep the 200 ms default.

Non-goals: per-reader retention policies, new overrun/stats return types (deferred to `0.23` unified bus stats), or changing `moq-watch`'s default 200 ms monitor behavior.

## Plan

Imported 2026-12-27 from [#14634](https://github.com/moq-dev/moq/issues/14634).

Decided 2026-12-27 (maintainer, `/quest-import` of [#14634](https://github.com/moq-dev/moq/issues/14634)): ✅ plan `[XS]` in `0.22.x` adding `pub retention: Duration` (default `200 ms`, capped at `pub const MAX_RETENTION: Duration`, validated in `Bus::new`) to `#[non_exhaustive]` `moq_audio::bus::Config`, keeping `Reader::poll_read` and `Block::position` skip reporting unchanged (rejected: per-reader retention policy / overrun API in `0.23`; closing without a quest).

Verified locations on `origin/main`:

- `rs/moq-audio/src/bus.rs`:
  - `RETENTION = 200 ms`, `MAX_DELAY = 2 s`, `REACH = 200 ms`, `MAX_STRETCH = 2 s` (`lines 84-96`)
  - `#[non_exhaustive] pub struct Config` and `Default` (`lines 102-119`)
  - `Output::publish` history eviction keeping at least the newest block (`lines 503-522`)
  - `Bus::new` config validation and `frames(config.sample_rate, RETENTION)` calculation (`lines 559-578`)
  - `Driver` and `Driver::advance` passing `self.retention` to `publish` (`lines 832-915`)
  - `Reader` doc and `poll_read` skip-ahead behavior (`lines 1352-1380`)
- `rs/moq-watch/src/audio.rs:64`: `Pcm` doc noting the default 200 ms reader skip (uses `Config::default()`, so its behavior stays identical).

### Design and implementation

1. **Add `MAX_RETENTION` and `Config::retention` (`rs/moq-audio/src/bus.rs`)**:
   - Export `pub const MAX_RETENTION: Duration` (e.g. `Duration::from_secs(2)`, matching `MAX_DELAY` and `MAX_STRETCH`; at 48 kHz 7.1-channel `f32` PCM, 2 s is ~3 MiB per mix, comfortably bounding memory for a stalled reader while giving 10x `REACH` headroom for stalled encoders).
   - Add `pub retention: Duration` to `#[non_exhaustive] pub struct Config`, initialized to `RETENTION` (`200 ms`) in `Config::default()`.
   - In `Bus::new(config: Config)`:
     - Reject `config.retention > MAX_RETENTION` with `Error::Unsupported(...)` (matching how `Strip::set_delay` / `Bus::positioned` validate `MAX_DELAY` and `MAX_STRETCH`).
     - Compute `let retention = frames(config.sample_rate, config.retention);` instead of hardcoding `RETENTION`.
     - Note: `Output::publish` (`lines 517-521`) already keeps `history.blocks.len() > 1` so even `Duration::ZERO` retains the newest block cleanly without panicking or dropping every block.
   - Update `Reader`'s doc comment (`rs/moq-audio/src/bus.rs:1352-1357`) and `Driver::retention`'s comment (`line 832`) to reference `Config::retention` (default `200 ms`) instead of a hardcoded `200 ms`.
2. **Tests (`rs/moq-audio/src/bus.rs` / test module)**:
   - Verify `Config::default()` preserves the existing 200 ms skip behavior for monitors (`Block::position` jumps cleanly once a reader falls >200 ms behind).
   - Verify a bus configured with higher `retention` (e.g. `500 ms` or `1 s`) retains every block across a full `REACH` (200 ms) catch-up burst plus several 10 ms `Driver::advance` ticks, so a reader that wakes afterwards reads every block in order with no gap.
   - Verify a reader stalling past the configured `retention` skips ahead cleanly to the oldest retained block with accurate `Block::position` jump, without blocking the driver or another active reader.
   - Verify `Bus::new` rejects `retention > MAX_RETENTION` loudly and accepts `retention == MAX_RETENTION` and `retention == Duration::ZERO` (keeping the latest block).
   - Run `just rs fast moq-audio`, `just api-diff --deny --changed=origin/main`, and `just check`.

Public API: additive (`moq_audio::bus::MAX_RETENTION` and `moq_audio::bus::Config::retention` on `#[non_exhaustive]` `Config`). Wire: none.

## Closes

- [#14634](https://github.com/moq-dev/moq/issues/14634)

## Related

- [Redesign PipeWire playback exclusion, 0 dBFS playback limiter, and unified audio bus stats in 0.23](/quest/0.23.x/audio-pipewire-limiter-and-bus-stats.md) - `0.23` unified audio bus overrun/dropout stats
