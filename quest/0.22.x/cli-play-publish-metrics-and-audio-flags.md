# [M] Structured CLI play/publish metrics and audio flags

## Goal

`moq play` file output and `moq import` expose explicit mono WAV output,
structured playout/peer/monotonic metrics, `--audio-kind` on `import raw`, and
the lowest active subscriber send estimate in `--listen` reports so test
harnesses and benchmarks need no log scraping, extra processes, or post-process
audio conversion.

Boundaries and non-goals:

- Keep `version.json` `phase = "additive"` (`just api-diff --deny` passes) and
  make zero wire changes.
- Do **not** add `--report-file`: `moq export report` already reads and prints
  the catalog `stats` report track.
- Item 4 from `#13806` (`--listen` certificate HTTP endpoint bound-address
  logging) already shipped inline in
  [moq-dev/moq#13823](https://github.com/moq-dev/moq/pull/13823).

## Plan

Origin context: [moq-dev/moq#12736](https://github.com/moq-dev/moq/pull/12736).
Decided 2026-12-24 (maintainer, `/quest-import` of
[moq-dev/moq#13806](https://github.com/moq-dev/moq/issues/13806)):

- ✅ Plan explicit mono `--output-audio`, structured play stats (monotonic +
  wall timestamps), `--audio-kind` on `import raw`, and lowest-session send
  estimate, **dropping `--report-file`** in favor of existing `export report`
  (rejected: adding `--report-file`, or closing items 1–3 & 5).

### 1. Explicit mono `--output-audio`

Because the pulled PCM format is chosen before the catalog arrives
(`rs/moq-cli/src/play/file.rs:193, 221`, defaulting to 48 kHz stereo at
`rs/moq-watch/src/audio.rs:48-56`), use an explicit channel flag rather than
inferring channels from the catalog:

- Add an additive flag on `moq play` (`rs/moq-cli/src/play/args.rs`), e.g.
  `--output-audio-channels <mono|stereo>` (default `stereo`), validated in
  `Args::validate()` to require `--output-audio` (failing loudly if passed
  without `--output-audio`).
- Build one `moq_watch::audio::Format` from the flag in
  `rs/moq-cli/src/play/file.rs:193`, pass it into `record(...)` and
  `Writers::finish(...)` (replacing the three separate `Format::default()`
  calls at `file.rs:193, 221, 616`), so the pulled PCM mix, WAV header, and
  manifest `audio.channels` all match (`1` for mono, `2` for stereo).

### 2. Structured file-playback stats (`moq play --metrics`)

Extend `rs/moq-cli/src/play/file.rs:26-100` and the underlying player/monitor
stats additively:

- **Monotonic timestamps beside wall time**: keep `wall` (Unix microseconds on
  `Record::Frame`) and `start` (Unix microseconds on `AudioManifest`) intact
  for cross-host latency, and add monotonic timestamps beside them (e.g.
  `at` in microseconds since playback start on `Record::Frame`, and monotonic
  origin/start offset on `Manifest` / `AudioManifest`) using `kio::clock::Instant`
  so intra-process pacing/jitter checks are immune to wall-clock jumps.
- **Peer implementation**: `moq_net::Session::peer_implementation` already
  exists (`rs/moq-net/src/session.rs:374-381`). Surface it additively on
  `moq_tokio::connection::Monitor` (e.g.
  `pub fn peer_implementation(&self) -> Option<String>`, populated when the
  active session's `peer_implementation()` resolves) and record
  `peer_implementation` (skipping when `None`) in `Manifest`.
- **Audio playout counters (`skips`, `trimmed`, `underruns`, `accelerated`)**:
  - `moq_watch::Stats` (`rs/moq-watch/src/player.rs:198-211`, `#[non_exhaustive]`)
    already exposes `trimmed: Duration` and `skips: u64`. Add `underruns: u64`
    and `accelerated: Duration`.
  - Expose `underruns` and `accelerated` from `moq_audio::playout::Observation`
    (`rs/moq-audio/src/playout/observe.rs:53-62`, `#[non_exhaustive]`) and
    `moq_audio::playout::output::Sink` (`rs/moq-audio/src/playout/output.rs:89`):
    - `playback::Sink` (`Output::Speaker`) currently tracks only `underruns` on
      `self.stats()` (`rs/moq-audio/src/playback/sink.rs:123-126`); `accelerated`
      is currently tracked per device in `playback::Observation`
      (`rs/moq-audio/src/playback/observe.rs:82`, fed by `mixer.rs:462`) and
      needs a per-sink counter exposed on `playback::Stats`.
    - `playout::Channel` / `bus::Positioned` (`Output::Pcm`,
      `rs/moq-audio/src/playout/mix.rs`, `rs/moq-audio/src/bus.rs:1221`) holds
      `ring::Producer`, whereas `skips`, `trimmed`, and `accelerated` live on
      `ring::Consumer` (`rs/moq-audio/src/ring.rs:1247-1260`); share those
      reader-side counters back to `bus::Positioned` and surface `underruns`,
      `accelerated`, `skips`, and `trimmed` through `playout::Channel` into
      `Observation` and `moq_watch::Stats`.
  - Record `skips`, `trimmed` (ms or micros matching existing schema clarity;
    document units explicitly on the struct fields), `underruns`, and
    `accelerated` in `AudioManifest` on `Record::Manifest`.

### 3. `--audio-kind` on `moq import raw`

- Add `--audio-kind <music|voice>` (default `music`) to `RawArgs`
  (`rs/moq-cli/src/publish.rs:233`).
- Wire it into `Audio::open` (`rs/moq-cli/src/publish/file.rs:286-288`),
  mapping to `moq_audio::encode::Kind::Music` / `Kind::Voice`. Keep `music` as
  the default (deliberate: `voice` stops sending through silence, which test
  clips contain intentionally).

### 4. Lowest-session send estimate in `--listen` reports (no `--report-file`)

- `rs/moq-cli/src/inbound.rs:126-148` already maintains the lowest send
  estimate across active inbound subscriber sessions for the publisher's
  encoders, but `rs/moq-cli/src/report.rs:49-68` (`transport()`) and
  `report::Stats` (`rs/moq-cli/src/report.rs:97-135`) only read
  `Monitor::stats().estimated_send_rate` from a dialed `--connect` connection.
- Expose a passive read of the current lowest estimate on `Inbound` (or pass
  an `Option<moq_net::bandwidth::Consumer>` / `Option<inbound::Inbound>` into
  `report::Stats` and `report::gateway` from `rs/moq-cli/src/main.rs:658-686, 884-895`)
  without holding extra demand that would start probing when nothing reserves
  bandwidth.
- In `report::transport()`, populate `transport.rate` with the minimum of the
  dialed `Monitor`'s `estimated_send_rate` (when present) and `Inbound`'s
  lowest subscriber send estimate (when present), matching how `spawn_moq`
  combines allocators via `Allocator::lowest`.
- Do not add `--report-file` (`moq export report` already covers reading and
  printing reports).

### 5. Tests and verification

- Unit/integration tests covering:
  - `moq play --output-audio ... --output-audio-channels mono` writes a 1-channel
    WAV and reports `channels: 1` in `--metrics`; passing
    `--output-audio-channels` without `--output-audio` errors.
  - `moq play --output-video/--output-audio --metrics` emits monotonic + wall
    timestamps, `peer_implementation`, and `skips` / `trimmed` / `underruns` /
    `accelerated` in the manifest (with mocked clock / deterministic audio
    pipeline).
  - `moq import raw --audio-kind voice` vs default `music` selects the matching
    `moq_audio::encode::Kind`.
  - `--listen` publisher `--report` carries the lowest inbound session's send
    estimate in `transport.rate`.
- Run `just api-diff --deny` and `just ci`.

Public API: additive fields on `#[non_exhaustive]` `moq_audio::playout::Observation` and `moq_watch::Stats`; additive `moq_tokio::connection::Monitor::peer_implementation`; additive `moq play` / `moq import raw` CLI flags and NDJSON fields. Wire: none.

## Closes

- [#13806](https://github.com/moq-dev/moq/issues/13806)

## Related

- [Event-driven viewer bitrate tracking for moq --listen encoders](/quest/0.23/dynamic-allocator-lowest.md) - touches the same inbound lowest-session send-estimate path in `0.23`
