# [S] Bound late muxRate padding wait on tight-delay TS exports

## Goal

When `muxRate` arrives late on a TS export at a tight `--delay`, padding either
starts within a bounded time (padding without the audio lead when every slot
still has room for the audio) or logs why it is waiting, without sending audio
late.

Non-goals: changing public `moq-mux` APIs or wire formats; reverting
[moq-dev/moq#13093](https://github.com/moq-dev/moq/pull/13093)'s immediate
unpadded start.

## Plan

Decided 2026-12-22 (maintainer): pad without audio lead when every slot
has room and log otherwise (alternatives: log only; close and rely on
`--mux-rate` or longer `--delay`).

Verified root cause (`rs/moq-mux/src/container/ts/export.rs:3280-3289,3361`,
regression introduced by
[moq-dev/moq#13093](https://github.com/moq-dev/moq/pull/13093)):

- In `advance_audio_lead` (`:3280-3289`), usable `spare` subtracts one 25 ms
  `PCR_INTERVAL` from `engine.spare_seen()`. When `muxRate` arrives after
  start on a constant-rate audio-only multiplex slower than the audio T-STD
  fill rate (e.g. 128 kb/s E-AC-3 in a 400 kb/s multiplex) at a tight `--delay`
  (200-300 ms), ~25 ms of arrival margin leaves zero usable spare (`after ==
  carried`, so `without_lead` stays true).
- At `:3361`, `waiting && (without_lead || stalled_windows < 2)` re-enters
  `RateHandoff::WaitingForSpare` on every epoch with no upper bound and no log,
  leaving the output unpadded for 8.6-11.75 s on PR `#13093`.

Steps:

1. **Reproduce the tight-delay stall:** add a deterministic test reproducing a
   late 400 kb/s `muxRate` on 128 kb/s E-AC-3 at 200-300 ms delay where
   `spare_seen <= PCR_INTERVAL` keeps `WaitingForSpare` spinning.
2. **Bound the stalled `without_lead` handoff in `advance_audio_lead`:**
   - Once `stalled_windows` reaches its bound (e.g. 2 whole windows with no
     lead growth) while `without_lead` is true, check from the scheduler's slot
     capacity and audio track bitrate/frame size whether every PCR slot at the
     target `mux_rate` still has room for the audio without sending frames late.
   - When every slot has room, leave `WaitingForSpare` and transition to
     padding (`Draining` / `Settled`) without the extra audio lead, preserving
     audio timeliness and T-STD invariants.
   - When slots do not have room without the audio lead, keep audio on time and
     emit a once-per-handoff `tracing::warn!` explaining why padding is waiting
     (target rate, delay, and that `--mux-rate` or a larger `--delay` avoids
     the wait).
3. **Verify:** test both branches (slot has room -> pads within bounded windows
   with zero late audio; slot lacks room -> logs warning and sends no audio
   late), re-run the E-AC-3 200 ms / 300 ms fresh-join repro, run `just test ts`
   coverage for audio-only and tight-delay arms, and run `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/13093 to merge, which introduces the immediate unpadded TS start

## Closes

- [#13112](https://github.com/moq-dev/moq/issues/13112)

## Related

- [moq-dev/moq#13093](https://github.com/moq-dev/moq/pull/13093) - culprit PR introducing the tight-delay late-`muxRate` handoff regression
