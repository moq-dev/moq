# [L] Hang rendition start/end windows for barge-in, splicing, and DVR

## Goal

Hang audio, video, and text renditions carry optional media-clock presentation
bounds (`start`, `end`, and `timescale` defaulting to `1000` milliseconds) in
`catalog.json`, specified in [the hang draft](/drafts/draft-lcurley-moq-hang.md)
and implemented across `rs/hang`, `js/hang`, Watch (`js/watch`), and native
playback (`rs/moq-cli`). Setting `end` on a rendition lets a publisher cut
faster-than-real-time queued speech on barge-in, splice cleanly across format
changes, or retain a declarative edit list until ended renditions age out,
while normal live-stream transient track drops keep draining decoded audio
smoothly.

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
- ✅ Keep ended renditions in `catalog.json` until their media ages out of
  retention, then remove them (rejected: removing a rendition immediately on
  barge-in, which loses timeline history for DVR, archive, and coalesced
  catalog snapshots).
- ✅ Replace `quest/0.22.x-later/player-unfinished-audio.md`
  ([moq-dev/moq#10955](https://github.com/moq-dev/moq/pull/10955)) with this
  quest in `0.23.0-wire`, since adding catalog fields is a wire addition and
  `0.22.x-later` forbids wire changes.

Guidance:

- **Hang draft & catalog schemas (`drafts/draft-lcurley-moq-hang.md`,
  `rs/hang`, `js/hang`):**
  - Add optional `start`, `end`, and `timescale` to `CommonExtensions` for
    audio, video, and text renditions (`start` inclusive, `end` exclusive, in
    `timescale` units where omitted `timescale` means `1000` ms; refuse
    `timescale == 0`, out-of-range integers, `null`, or `end < start` as
    malformed).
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
  - Retention and compatibility: publishers keep ended renditions in
    `catalog.json` while retained for late or DVR joiners (such as `Max Age`)
    and remove them once aged out. Document Hang-03 compatibility (older
    consumers ignore `start`/`end` and entry `version`, so publishers that do
    not need DVR retention can remove ended renditions once unsubscribed).
    Check `rs/moq-mux` MSF conversion behavior so rendition windows are either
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
    the next rendition covering `>= end`.
- **Verification:**
  - Rust and TypeScript catalog round-trip and validation tests (`timescale ==
    0`, `end < start`, `start`/`end` conversion across timescales such as
    `1000`, `48000`, `90000`, `1_000_000`).
  - Watch unit tests covering: faster-than-real-time barge-in with 25 s
    lookahead truncated immediately when `end` arrives at live edge, behind-edge
    playback draining cleanly to exact `end` and discarding `>= end`, coalesced
    catalog jumps across multiple turns (`audio-1` -> `audio-4`), transient
    unfinished track drop without `end` continuing to drain smoothly, gapless
    splice with `old.end == new.start` across a format change, and DVR seek
    into a retained ended rendition.
  - `just rs test -p moq-cli --features play`, Chromium media tests,
    `just drafts check`, `bun run --cwd doc check`, and `just check`.

Public API: additive optional `start`, `end`, and `timescale` fields on Hang
audio, video, and text rendition configs (`rs/hang` structs are
`#[non_exhaustive]`; `@moq/hang` schemas gain optional fields) plus
playhead-aware selection helpers. Wire: additive Hang catalog rendition fields
in `moq-hang-04`.

## Related

- [Implement the moq-agent Rust crate](/quest/m3/agent/rust.md) - publishes
  rendition `start`/`end` windows on barge-in
- [Implement the @moq/agent TypeScript package](/quest/m3/agent/js.md) - plays
  agent broadcasts using Hang rendition windows
- [moq-dev/moq#10940](https://github.com/moq-dev/moq/issues/10940) - `moq-gst`
  follow-up (update to honor Hang rendition `start`/`end` instead of cutting on
  unfinished track end)
