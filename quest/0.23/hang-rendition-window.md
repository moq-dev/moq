# [L] Hang rendition start/end windows for barge-in, splicing, and DVR

## Goal

Hang audio, video, and text renditions carry optional media-clock presentation
bounds (`start`, `end`, and `timescale` defaulting to `1000` milliseconds) in
`catalog.json`, specified in `moq-hang-05`
([the hang draft](/drafts/draft-lcurley-moq-hang.md)) and implemented across
`rs/hang`, `js/hang`, Watch (`js/watch`), and native playback (`rs/moq-cli`).
Setting `end` on a rendition lets a publisher cut faster-than-real-time queued
speech on barge-in, splice cleanly across format changes, or retain a
declarative edit list until retired renditions pass a broadcast-level retention
cutoff, while normal live-stream transient track drops keep draining decoded
audio smoothly.

## Plan

Decided 2026-12-07 (maintainer, after closing
[moq-dev/moq#10827](https://github.com/moq-dev/moq/pull/10827)):

- ✅ Add optional `start` (`0..=2^53-1`, inclusive), `end` (`0..=2^53-1`,
  exclusive), and `timescale` (`1..=2^32-1`, defaulting to `1000` ms) to Hang
  audio, video, and text renditions (rejected: overloading unfinished track end
  `Err` as a global Hang barge-in cut, which cuts buffered audio on normal
  live-stream network drops and drove eight review rounds of implicit Watch
  ring-ownership edge cases; per-section `audio.cut`/`video.cut` counters; a
  broadcast-wide `sync.cut` counter; container/track cut frames or a `moq-lite`
  reset reason code; defaulting `timescale` to `1_000_000` us or tying directly
  to `sync.clock.timescale`).
- ✅ Keep ended renditions in `catalog.json` until their media ages out of a
  broadcast-level retention cutoff (bounded by both history duration and count),
  then remove them and drop their retired track producers (rejected: removing a
  rendition immediately on barge-in, which loses timeline history for DVR,
  archive, and coalesced catalog snapshots).
- ✅ Replace `quest/0.22.x-later/player-unfinished-audio.md`
  ([moq-dev/moq#10955](https://github.com/moq-dev/moq/pull/10955)) with this
  quest in `0.23.0-wire`, since adding catalog fields is a wire addition and
  `0.22.x-later` forbids wire changes.

Guidance:

- **Hang draft & catalog schemas (`drafts/draft-lcurley-moq-hang.md`,
  `rs/hang`, `js/hang`):**
  - Target `moq-hang-05` (`moq-hang-04` already shipped in `0.22.0`; add the
    `moq-hang-05` changelog entry when the `0.23` breaking phase opens).
  - Add optional `start`, `end`, and `timescale` to `CommonExtensions` for
    audio, video, and text renditions (`start` inclusive, `end` exclusive, in
    `timescale` units where omitted `timescale` means `1000` ms; refuse
    `timescale == 0`, out-of-range integers, `null`, or `end < start` as
    malformed).
  - Entry `version` and compatibility (`#catalog-version`): any rendition
    carrying `start` or `end` (which a `0.22` hang-04 reader would ignore,
    either playing queued interrupted speech or sticking on a retained ended
    `audio` rendition ranked ahead of `audio-1`) MUST write entry `version: 5`
    so hang-04 readers skip it cleanly rather than misreading it. Document that
    `0.22` hang-04 players do not play `version: 5` windowed renditions; a
    publisher that needs `0.22` fallback must publish an unwindowed rendition
    alongside (removing retired renditions immediately) until hang-05 players
    are deployed.
  - Track identity (`#identity`): `start` and `timescale` are fixed once
    declared for a track; `end` is live state (setting or tightening `end` in
    place never recreates a decoder).
  - Playout semantics: consumers trim/skip samples or cues before `start`,
    discard queued samples or cues at or after `end` immediately when `end` is
    observed (cutting immediately if the playhead is already at or past `end`,
    or playing cleanly up to `end` if behind it), and stop reading past `end`.
    A rendition with no `end` whose track ends unexpectedly (transient network
    or relay drop) drains already-decoded audio cleanly instead of cutting to
    silence; a clean finish or audio endpoint drains as before.
  - Broadcast-level retention cutoff: `moq-lite` `Max Age` requires a successor
    group on the same track to expire its last group, so single-turn retired
    tracks never expire via `Max Age` alone. Publishers MUST apply a
    broadcast-level history cutoff (both duration from current media/wall time
    and a maximum count `N` of retained ended renditions, evicting the oldest
    first) to drop both retired catalog entries and their underlying media
    tracks.
  - Check `rs/moq-mux` MSF conversion behavior so rendition windows are either
    mapped or handled consistently with existing Hang-only fields.
- **Playhead-aware rendition selection (`rs/hang`, `js/hang`, `js/watch`,
  `rs/moq-cli`):**
  - Update rendition selection (including `Audio::ranked` / video selection and
    Watch / `moq-cli` selectors) to be playhead-aware: select among enabled
    renditions whose `[start, end)` window covers the target playhead (treating
    absent `start` as `-infinity` and absent `end` as `+infinity`), preferring
    open or newer renditions once the playhead reaches an ended rendition's
    `end` rather than sticking on an ended rendition that sorts first
    alphabetically.
  - Watch (`js/watch`): clamp/truncate queued audio at `end` (reusing
    `RingBuffer.truncate` / declared-end handling) and apply `[start, end)`
    trimming for video and text as well. Ensure an ended rendition's truncation
    never clears samples placed by its successor, and support gapless handoff
    when `old.end == new.start` (including across sample-rate or channel-count
    format changes).
  - Native playback (`rs/moq-cli`): clamp/flush the active rendition's sink at
    `end` on catalog update without changing `moq_audio::decode::Consumer::read`
    error semantics or adding lifecycle query methods, and switch cleanly to
    the next rendition covering `>= end`. Also propagate a newly arriving or
    tightened `end` to any retired rendition already draining in `tails`
    (`rs/moq-cli/src/play/media.rs`), so a coalesced catalog update that both
    adds `audio-2` and sets `end` on `audio-1` truncates `audio-1`'s draining
    tail at `end`.
- **Verification:**
  - Rust and TypeScript catalog round-trip and validation tests (`timescale ==
    0`, `end < start`, entry `version: 5` written when `start`/`end` is set,
    `start`/`end` conversion across timescales such as `1000`, `48000`,
    `90000`, `1_000_000`).
  - Watch unit tests covering: faster-than-real-time barge-in with 25 s
    lookahead truncated immediately when `end` arrives at live edge, behind-edge
    playback draining cleanly to exact `end` and discarding `>= end`, coalesced
    catalog jumps across multiple turns (`audio-1` -> `audio-4`), transient
    unfinished track drop without `end` continuing to drain smoothly, gapless
    splice with `old.end == new.start` across a format change, and DVR seek
    into a retained ended rendition.
  - `just rs test -p moq-cli --features play` (including a test for a coalesced
    catalog update setting `end` on a rendition already draining in `tails`),
    Chromium media tests, `just drafts check`, `bun run --cwd doc check`, and
    `just check`.

Public API: additive optional `start`, `end`, and `timescale` fields on Hang
audio, video, and text rendition configs (`rs/hang` structs are
`#[non_exhaustive]`; `@moq/hang` schemas gain optional fields) plus
playhead-aware selection helpers. Wire: `moq-hang-05` entry `version: 5`
catalog rendition fields (`start`, `end`, `timescale`).

## Related

- [Implement the moq-agent Rust crate](/quest/0.23/agent/rust.md) - publishes
  rendition `start`/`end` windows on barge-in
- [Implement the @moq/agent TypeScript package](/quest/0.23/agent/js.md) - plays
  agent broadcasts using Hang rendition windows
- [moq-dev/moq#10940](https://github.com/moq-dev/moq/issues/10940) - `moq-gst`
  follow-up (update to honor Hang rendition `start`/`end` instead of cutting on
  unfinished track end)
