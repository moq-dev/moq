# [XS] Post-fix audio listening checkpoint on desktop

## Goal

Re-capture the blinded speech and music listening comparison after the three open `audio-playout-fixes` quests land, then have the maintainer listen on `desktop` and decide whether to file follow-up work for short-loss PLC, comfort-noise shaping, or music WSOLA tuning before deleting this checkpoint quest.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12402](https://github.com/moq-dev/moq/issues/12402)):

- ✅ Gate the listening checkpoint after the three open `audio-playout-fixes` quests land so listening evaluates post-fix output (rejected: listening to the pre-fix 2026-12-17 baseline now; closing).

Steps once the three `## Required` quests land:

- Run `just test audio-quality --listen --out ~/work/moq/.tmp/audio-listening-post-fix` on an idle Linux host with PulseAudio and ffmpeg (`desktop`) to generate the blinded `listen/index.html` and `listen-table.md` comparing reference, Chromium (`@moq/watch`), and native (`moq play`) across `near-zero`, `congestion`, `evict`, `drift-slow`, `drift-fast`, `bluetooth`, and `ptt`.
- Have the maintainer listen on `desktop` and decide the three perceptual calls (short-loss PLC, comfort-noise shaping, music WSOLA tuning).
- File follow-up GitHub issues for any perceptual work the maintainer chooses, then delete this checkpoint quest.

Public API: none. Wire: none.

## Waiting

- Maintainer (PC): On `desktop`, once the post-fix `just test audio-quality --listen` bundle is generated after the three required quests land (the pre-fix baseline was at `~/work/moq/.tmp/audio-listening-2026-12-17/index.html`), open `listen/index.html` and decide three perceptual calls: (1) short-loss PLC under `congestion` and `evict` (conceal 1–2 lost frames vs silence), (2) comfort-noise shaping in `speech/ptt` and `bluetooth` (keep, reshape, or remove), and (3) music WSOLA tuning in `music` `drift-fast`, `drift-slow`, and `evict` (keep vs adjust window/rate limits). Cleared once the decisions are recorded and any chosen follow-up issues are filed.

## Required

- [Fix browser audio deadlines, decoder timestamps, and clock lifecycle](/quest/0.22.0/audio-playout-fixes/browser-playout.md) - land browser playout fixes before post-fix listening capture
- [Complete native playout backlog, transitions, and click fixtures](/quest/0.22.0/audio-playout-fixes/native-playout.md) - land native playout fixes before post-fix listening capture
- [Fix shared sync clock deadband, underflow clamping, and active-audio rise easing](/quest/0.22.0/audio-playout-fixes/sync-clock.md) - land shared sync clock fixes before post-fix listening capture

## Closes

- [#12402](https://github.com/moq-dev/moq/issues/12402)
