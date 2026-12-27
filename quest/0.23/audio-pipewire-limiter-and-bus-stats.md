# [M] Redesign PipeWire playback exclusion, 0 dBFS playback limiter, and unified audio bus stats in 0.23

## Goal

In `0.23`, deliver clean replacements for the three native audio changes reverted/unexported from `0.22` (`#14491`, `#14388`, and `#14487`'s `bus::Stats`):

1. **PipeWire system capture exclusion**: exclude our own playback without assuming strict `Client -> Node -> Port` registry arrival order (handling recycled `pw_map` global IDs and late recorder-PID binding), sharing one owner-classification parser with `Target::App`, and documenting or preserving sink volume/mute semantics cleanly.
2. **0 dBFS playback limiter**: add a real-time-safe lookahead limiter on the native playback mixer with a `0.0 dBFS` (or `-0.1 dBTP`) ceiling so clean single streams pass at true unity gain (`1.0`), and align `Observer`/`Ledger::add` with the lookahead delay so `Observation::quiet` and `stalled` are never skewed by 5 ms.
3. **Unified audio bus stats**: expose dropout/correction stats with consistent units (all `Duration` or all bus-rate frames: never mixing input-rate `dropped_frames` with bus-rate `padded_frames`/`trimmed_frames`) and consistent naming across `bus::Live`, `bus::Positioned`, and `playback::Stats`.

Non-goals: compressing clean unity-gain playback at `-1.0 dBFS`, allocating on real-time audio callbacks, or changing wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14491` and `#14388`, unexport `#14487`'s `bus::Stats` in `0/` (`/quest/0/revert-audio-pipewire-limiter-and-bus-stats.md`), and redesign all three cleanly in `0.23`.

Design constraints learned from the reverted `0.22` attempts:

- **PipeWire (`#14491`)**: buffer `Node` and `Port` globals unconditionally and reconcile in `relink()` (never dropping nodes/ports that arrive before their `Client`/`Node` due to `pw_map` ID recycling); defer client classification until our own recorder client ID is bound instead of permanently caching `Err("unknown PipeWire recorder PID")`; unify `Owner::from_props` and recorder exclusion into one parser.
- **Playback limiter (`#14388`)**: use `0.0 dBFS` (or `-0.1 dBTP`), keep `allocation::measure` zero-alloc coverage on the callback thread, and either measure `Ledger::add` pre-limiter or delay `supplied`/`playing` alongside the 239-frame limiter delay.
- **Bus stats (`#14487`)**: use one consistent unit (prefer `Duration` matching `playback::Stats`, or explicitly bus-rate frames everywhere) and scope/nest the stats type cleanly (e.g. `bus::live::Stats` or unified `bus::ChannelStats`) across `Live` and `Positioned`.

Validation:

- Run `just rs fast moq-audio`, `just rs fast moq-watch`, and `quest gate just ci`.

Public API: `0.23` `moq-audio` bus stats API and PipeWire capture behavior. Wire: none.

## Related

- [Revert #14491 (PipeWire rewrite) and #14388 (limiter), and unexport #14487 bus::Stats](/quest/0/revert-audio-pipewire-limiter-and-bus-stats.md) - reverts/unexports before `0.22` release
