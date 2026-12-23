# [S] Limit the interop audio gap gate to the track-change handoff

## Goal

Apply the one-frame silence limit in `followAudio`
(`test/interop/clients/js/media.ts`) strictly to the track-change handoff phase,
and report later steady-state underruns separately without failing the gap
check. The full-window tone and A/V sync checks stay as they are, so a silence
long enough to break them still fails.

## Plan

Decided 2026-12-22 (afk, /quest-afk): narrow the 20 ms failure limit to the
track-change handoff window and report later steady-state underruns without
failing: prevents false switch-gap flakes on busy hosts without loosening the
handoff bound, though it changes what the test fails on (rejected: fail later
underruns under their own name; close and keep #13061's timestamped failure).

`followAudio` (`test/interop/clients/js/media.ts:739-810`) currently taps the
player's audio output from before `change()` until the end of the ~4 s
`observe()` window and grades the single longest silence anywhere in that
window. On a busy host, an ordinary steady-state underrun 3.4 to 4.1 s after a
gapless track change fails the `audio gap` check, even though
`js/watch/AGENTS.md` (line 2) states that zero underruns is not a goal and
`assertMedia` still grades tone and A/V sync across the full window.

- **Split handoff and steady-state phases in the worklet**: update
  `test/interop/clients/js/public/gap-worklet.js` to track handoff silence and
  steady-state silence in separate phases, so a long late underrun cannot mask a
  shorter handoff gap.
- **Cover actual takeover before ending the handoff phase**: `arrived(sample,
  before)` reads `el.audio.source.out.config`/`track`
  (`test/interop/clients/js/src/probe.ts:200-236`), which update on catalog or
  target selection before `AudioDecoder.#takeover`
  (`js/watch/src/audio/decoder.ts:1382`) splices the replacement track's first
  usable PCM frame. Ending the handoff phase at `arrived` + buffered delay alone
  can transition before `#takeover` on a loaded host and hide a real splice gap.
  In `followAudio` (`test/interop/clients/js/media.ts:739-810`), hold the
  handoff phase past `arrived(sample, before)` for the player's buffered delay
  plus a fixed takeover margin (e.g. 1 s, covering slow subscription, encoder
  restart, and decoder warmup on a loaded host while still ending well before
  the 3.4 to 4.1 s steady-state underruns, without adding public `@moq/watch`
  API) before switching the worklet to the steady-state phase. No public signal
  marks `#takeover`, so a splice later than the margin is only reported: log when
  each phase's longest silence started (as `at` does today) so it stays visible.
- **Gate handoff, report steady-state**: keep the one-frame silence limit
  (20 ms for Opus, 1024 samples for AAC) on the handoff phase, and log any
  steady-state silence separately as report-only output. Update
  `test/interop/README.md` (around line 566) to document the handoff scope and
  separate steady-state reporting.
- **Verify**: prove both phases independently (a silence over one frame during
  handoff still fails even if a longer steady-state underrun occurs later; a
  steady-state underrun just over one frame alone reports without failing the gap
  check) and run `just test media`.

Public API: none. Wire: none.

## Closes

- [#13067](https://github.com/moq-dev/moq/issues/13067)
