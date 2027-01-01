# [S] Add 0 dBFS playback limiter and unified audio bus stats

## Goal

Deliver clean replacements for the two remaining native audio changes reverted/unexported from `0.22` (`#14388` and `#14487`'s `bus::Stats`; PipeWire system capture exclusion moved into [cpal-alsa-runtime.md](/quest/0.23.x/cpal-alsa-runtime.md) so PipeWire capture is rewritten once onto `kodecs-pipewire`):

1. **0 dBFS playback limiter**: add a real-time-safe lookahead limiter on the native playback mixer with a `0.0 dBFS` (or `-0.1 dBTP`) ceiling so clean single streams pass at true unity gain (`1.0`), and align `Observer`/`Ledger::add` with the lookahead delay so `Observation::quiet` and `stalled` are never skewed by 5 ms.
2. **Unified audio bus stats**: expose dropout/correction stats with consistent `Duration` units (never mixing input-rate `dropped_frames` with bus-rate `padded_frames`/`trimmed_frames`) and consistent naming across `bus::Live`, `bus::Positioned`, and `playback::Stats`.

Non-goals: compressing clean unity-gain playback at `-1.0 dBFS`, allocating on real-time audio callbacks, touching PipeWire capture (owned by [cpal-alsa-runtime.md](/quest/0.23.x/cpal-alsa-runtime.md)), or changing wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14491` and `#14388`, unexport `#14487`'s `bus::Stats`, and redesign cleanly after `0.22`.

Updated 2027-01-01 (maintainer, `/quest-plan` vision backlog audit): ✅ move the PipeWire system-capture exclusion constraints (`#14491`) into [cpal-alsa-runtime.md](/quest/0.23.x/cpal-alsa-runtime.md) (which rewrites `rs/moq-audio/src/capture/pipewire.rs` onto `kodecs-pipewire`) so PipeWire capture is not written twice, narrowing this quest to `[S]` for the playback limiter and unified `Duration` bus stats.

Design constraints learned from the reverted `0.22` attempts:

- **Playback limiter (`#14388`)**: use `0.0 dBFS` (or `-0.1 dBTP`), keep `allocation::measure` zero-alloc coverage on the callback thread, and either measure `Ledger::add` pre-limiter or delay `supplied`/`playing` alongside the 239-frame limiter delay.
- **Bus stats (`#14487`)**: use `Duration` everywhere (matching `playback::Stats`) and nest the stats type cleanly (`bus::live::Stats` or unified `bus::ChannelStats`) across `Live` and `Positioned`.

Validation:

- Run `just rs fast moq-audio`, `just rs fast moq-watch`, and `quest gate just ci`.

Public API: additive `moq-audio` bus stats API and playback limiter behavior. Wire: none.

## Related

- [moq-audio's Linux audio leaves cpal for hosts loaded at runtime](/quest/0.23.x/cpal-alsa-runtime.md) - carries the PipeWire system-capture exclusion constraints from `#14491`
