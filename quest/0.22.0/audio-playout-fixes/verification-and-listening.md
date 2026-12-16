# [M] Capture real-speech/music listening baseline and build post-render click detector

## Goal

Capture an immediate, loudness-matched listening baseline of real speech and
polyphonic music through both browser and native audio playout, build a
deterministic post-render click/discontinuity detector (ready for the playout
fix quests to gate), and file a maintainer listening-checkpoint issue before
marking the PR ready so real human ears decide whether short-loss PLC,
comfort-noise shaping, or music-specific WSOLA tuning are warranted. Non-goals:
enforcing `clicks: 0` before the browser/native click fixes land, budgeting
`accelerated_ms_per_min` (kept report-only per `test/audio-quality/README.md:398-399`),
or adding `@meowdia/stray` before listening shows a need.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`): ✅ pull
lightweight real-speech/music listening forward into `0.22.0` alongside the
verified bug fixes, and build the click detector on post-render PCM before
enforcing zero-click gates (rejected: deferring listening to `0.22.x`;
speculating on comfort-noise shaping or `stray` PLC before listening).

Implementation:

- **Shared post-render path & real clips (`js/watch/src/audio/render-worklet.ts:71-101`, `js/watch/src/audio/replay.test-util.ts:319-352, 428`, `js/watch/src/playback.test-util.ts`):**
  - Extract the worklet's per-quantum rendering step (ring read + fades + comfort noise) into a pure helper shared with `replay.test-util.ts`, and forward non-frame events (`end` / declared silence) so replays and listening exercise the production render path instead of raw `ring.read()`.
  - Add two freely licensed (CC0 / CC-BY / public domain, license verified) 48 kHz reference clips - one conversational speech clip (natural pauses and sibilants) and one polyphonic music clip (percussion transients and sustained chords) - shared with `/quest/0.22.x/audio-playout-quality/visqol.md`.
- **Immediate listening baseline (browser + native):**
  - Reuse the existing `test/audio-quality` browser tap (`test/audio-quality/clients/js/src/tap-worklet.ts:37-41`, which already receives rendered PCM) and native PulseAudio monitor (`test/native-play/play.py:72`) as the sole source of real-clip recordings, keeping `js/watch/src/playback.test-util.ts` for deterministic regressions, and export synchronized, loudness-matched WAV comparisons of the speech and music clips across realistic MoQ impairments (per `AGENTS.md`: bufferbloat congestion, relay `max_age` group eviction, clock drift, declared silence/PTT, and Bluetooth unmute - no random UDP packet loss).
  - Add a simple local blinded A/B playback page/command under `test/audio-quality/` (no runtime `@moq/watch` dependency) comparing clean reference vs browser vs native output, plus metrics.
  - Before marking the PR ready (linked in PR `## Follow-ups`), file a GitHub issue asking the maintainer to listen to the exported WAVs and decide whether short-loss PLC (e.g., prototyping unmodified `@meowdia/stray/parts` `Expand`/`Merge` as a test-only devDependency), comfort-noise shaping, or music-specific WSOLA tuning are needed.
- **Post-render click/discontinuity detector (`test/audio-quality/`):**
  - Build a deterministic detector testing waveform steps and periodic noise-envelope modulation (such as the 375 Hz comfort-noise buzz) separately, validated with seeded noise, deliberately broken fixtures, and clean percussion controls (no false positives on drum attacks).
  - Capture PCM before `test/audio-quality/clients/js/src/probe.ts:123` reduces it to counters, and add a separate post-gain test for `emitter.ts` mute/pause transitions.
  - Keep missing-media accounting independent of trailing zeros (which fades and codec PLC invalidate).
  - Report `clicks` without enforcing `clicks: 0` yet; `browser-playout.md` and `native-playout.md` enable zero-click assertions on controlled fixtures as they fix each runtime's discontinuities.

Public API: none. Wire: none.

## Related

- [Fix browser audio playout correctness, clicks, and clock lifecycle](/quest/0.22.0/audio-playout-fixes/browser-playout.md) - enables JS zero-click gates once browser discontinuities are fixed
- [Fix native Rust audio ring, resampler, clicks, backlog, and device bugs](/quest/0.22.0/audio-playout-fixes/native-playout.md) - enables Rust zero-click gates once native discontinuities are fixed
- [Report-only ViSQOL v3 perceptual scoring on real speech and music](/quest/0.22.x/audio-playout-quality/visqol.md) - reuses these captured speech and music clips
