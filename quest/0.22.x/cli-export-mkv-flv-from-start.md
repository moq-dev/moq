# [M] Read MKV and FLV exports from the start unless --delay is set

## Goal

`moq export mkv` and `moq export flv` read from the start unpaced by default (writing a whole finished recording, or a live broadcast from the oldest group still held, then keeping up with live, with audio and video interleaved in decode order even when tracks arrive at different rates), matching `fmp4`, `mp4`, `h264`, and `h265` from [moq-dev/moq#13631](https://github.com/moq-dev/moq/pull/13631), while an explicit `--delay <duration>` keeps live join and release-clock pacing.

Boundaries:

- Applies to the CLI defaults for `moq export mkv` and `moq export flv` and to from-start unpaced (`Delay { min: None, max: None }`) interleaving in `mkv::Export` and `flv::Export`. `moq-mux`'s `mkv::Export::with_auto_delay` and `flv::Export::with_auto_delay` remain intact (no public API break in `0.22.x`; `moq-rtmp` and `moq-hls` continue using `with_delay` / `with_auto_delay`).
- Latest catalog only, matching `doc/bin/cli.md` (catalog history replay is separate work in [mux-export-catalog-history](/quest/0.22.x/mux-export-catalog-history.md)).
- MPEG-TS (`moq export ts`, including `--passthrough`) stays paced and is handled in [ts-export-finished-recording](/quest/0.22.x/ts-export-finished-recording.md).
- No wire format or public Rust API changes.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13629](https://github.com/moq-dev/moq/issues/13629)): ✅ make `mkv` and `flv` read from the start unpaced unless `--delay` is set, and include a `MIGRATE.md` entry matching [moq-dev/moq#13631](https://github.com/moq-dev/moq/pull/13631) (rejected: keeping `flv` paced like `ts` while only making `mkv` unpaced; making `ts` unpaced as well, which would drop pacing for live TS players and modulators).

### 1. CLI default delay (`rs/moq-cli/src/subscribe.rs`, `rs/moq-cli/src/args.rs`)

- Today `run_mkv` (`rs/moq-cli/src/subscribe.rs:753-772`) and `run_flv` (`rs/moq-cli/src/subscribe.rs:952-971`) call `.with_auto_delay()` when `self.args.delay` is `None`, which joins live at 500 ms past catalog `delay + jitter` and drops a finished recording's frames as late with `Error::EmptyTrack` (`rs/moq-mux/src/error.rs:130`).
- Both `mkv::Export::with_delay` (`rs/moq-mux/src/container/mkv/export.rs:358`) and `flv::Export::with_delay` (`rs/moq-mux/src/container/flv/export.rs:568`) already accept `Delay::default().with_max(None)` (`min = None, max = None`): `with_delay` sets `auto = false`, resizes the jitter buffer to `Duration::ZERO` (unpaced, zero deadline drops, declared video reorder depth still honored), and `ExportSource` / `Delay` (`rs/moq-mux/src/container/consumer.rs:430-499`, `rs/moq-mux/src/container/source.rs:759-830`) subscribes with `Start::Oldest`, `Order::Ascending`, `unpaced()`, and `max_delay = Duration::MAX.min(track.info().max_age)`.
- Update `run_mkv` and `run_flv` so `None` passes `Delay::default().with_max(None)`, while `Some(delay)` continues calling `released(delay)` (`rs/moq-cli/src/subscribe.rs:1041`, setting both `min` and `max` to `delay`, so an explicit `--delay` restores paced live output and `--delay 0s` joins live unpaced).
- Extract `write_mkv(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin)` and `write_flv(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin)` (mirroring `write_fmp4`, `write_h264`, `write_h265`, and `write_ts`) so `rs/moq-cli/src/subscribe/test.rs` can exercise them in-process.
- Update `Buffered::delay` help text (`rs/moq-cli/src/args.rs:1476`) and `ContainerSink::delay` doc comment (`rs/moq-cli/src/args.rs:1392`) to state that omitting `--delay` on `mkv` and `flv` reads from the start unpaced (a whole recording, or a live broadcast from the oldest group still held), and passing `--delay <duration>` joins live and paces output by that fixed delay (which must exceed the source's declared `delay + jitter` for bursty sources such as HLS segments).
- Update doc comments on `mkv::Export::with_delay` (`rs/moq-mux/src/container/mkv/export.rs:344-358`) and `flv::Export::with_delay` (`rs/moq-mux/src/container/flv/export.rs:552-568`) to note that `max: None` with no `min` starts at the oldest group, skips nothing for staleness, and merges tracks by decode time.

### 2. Decode-order A/V merge in from-start unpaced mode (`rs/moq-mux/src/container/{source.rs,mkv/export.rs,flv/export.rs}`, `rs/moq-mux/src/jitter.rs`)

At zero delay, `jitter::Engine::poll_available` (`rs/moq-mux/src/jitter.rs:2477-2489`) releases any queued frame immediately in arrival order without waiting for pending tracks. Over a relay or archive, higher-priority audio (priority 80) arrives ahead of video (priority 60), so audio blocks/tags run tens of seconds ahead of video: MKV splits clusters every ~32 s on `i16` relative-timestamp overflow (`rs/moq-mux/src/container/mkv/export.rs:990-995`) and FLV tag timestamps jump backwards, stalling players or breaking A/V sync.

- Expose an internal `caught_up(&mut self, waiter: &kio::Waiter) -> bool` helper on `ExportSource` (`rs/moq-mux/src/container/source.rs`) backed by `Ordered::poll_largest` (`rs/moq-net/src/model/track/ordered.rs:626`): cache the latest reported `largest` position and `ended` flag (since `poll_largest` is a change-stream) and track the consumed group cursor across gaps/skips, returning `true` once the live feed has reported `largest` and every group up to `largest` has been read (and `false` while unread archived/in-flight groups remain below `largest` or before the feed reports `largest`).
- In `mkv::Export` and `flv::Export`, when running in from-start unpaced mode (`delay.min.is_none() && delay.max.is_none()`, i.e. `self.jitter.delay().is_zero()` with `self.delay.max.is_none()`):
  - Before popping the earliest frame from `self.jitter`, check whether any other unfinished, non-disabled track has no frame queued in `self.jitter` and is not `caught_up(waiter)`.
  - While such a track is still fetching earlier media (and no queued track has hit its `jitter` `MAX_BYTES` buffer cap), hold release and return `Poll::Pending` (with `waiter` registered via `fill()` / `caught_up()`) so both audio and video arrive before `self.jitter` picks the minimum decode time across tracks.
  - Once every unfinished, non-disabled track has at least one frame queued (or is `caught_up` at the live edge, e.g. a sparse/idle live track), or if a queued track reaches `MAX_BYTES` (bounding memory and preventing deadlock on a stalled track), release the earliest decode-time frame from `self.jitter`.
- Keep `--delay 0s` (`Delay { min: Some(0s), max: Some(0s) }`, live unpaced) releasing immediately as today so live low-latency zero-delay behavior does not add wait.

### 3. Migration note and docs (`rs/moq-cli/MIGRATE.md`, `rs/moq-cli/CHANGELOG.md`, `doc/bin/cli.md`)

- Add an entry to `rs/moq-cli/MIGRATE.md` under the unpublished `## 0.22.8 -> 0.22.9` section (matching the `#13631` entry at lines 5-15), explaining that `moq export mkv` and `moq export flv` now read from the start unpaced without `--delay`. Note explicitly that the previous default sized the release delay from the catalog (`500ms` plus the source's declared `delay + jitter`), so to restore paced live output pass `--delay 500ms` for smooth live sources or a larger `--delay` exceeding the source's declared `delay + jitter` (for example, segment duration plus `500ms` for bursty sources like HLS segments, since a shorter fixed delay fails with `Error::EmptyTrack`). Keep `--delay` as a duration rather than introducing a new `--delay auto` flag.
- Add a concise entry to `rs/moq-cli/CHANGELOG.md` and update `doc/bin/cli.md` (`Retention and latency`, lines 241-242, plus the `Export` example block) so `mkv` and `flv` are documented accurately alongside `fmp4`/`mp4`/`h264`/`h265` and `ts`/`rtmp`.

### 4. Verification

- Extend `exported()` and the recording and live-broadcast tests in `rs/moq-cli/src/subscribe/test.rs` (`an_export_reads_a_recording_from_the_start` at line 320 and `an_export_records_a_live_broadcast_from_the_oldest_group` at line 365) to cover `mkv` and `flv` through `import archive` across uptimes `0, 1, 35, 3600` seconds:
  - `--delay` unset delivers all 40 s of frames (`0..FRAMES`) immediately and records a live broadcast from the oldest held group to the end.
  - `--delay 0s` joins at the live edge (`whole[whole.len() - GOP..]`) without pacing.
  - `--delay 500ms` keeps paced live behavior (joining live and failing with `EmptyTrack` if every frame of a burst misses the delay).
- Add multi-track (audio + video) from-start unpaced tests in `rs/moq-mux` (`mkv/export_test.rs` and `flv/export_test.rs`) using `Delay::default().with_max(None)` where **video arrives late** (audio delivers 40 s immediately while video groups arrive in delayed chunks or after a stall), verifying interleaved monotonic decode-time output (no backwards FLV tag timestamps, no 32 s audio-ahead MKV cluster splits) and zero dropped frames; also verify that an idle/disabled live track caught up at the live edge does not stall active tracks, and that a permanently stalled track still releases once `MAX_BYTES` fills.
- Run `just ci` and `just api-diff --deny --changed=origin/main` (behavior-only CLI change and internal mux interleaving fix, no `!` in PR title).

Public API: none (behavior change in `moq-cli` and internal from-start interleaving in `moq-mux`; public Rust API unchanged). Wire: none.

## Related

- [#13629](https://github.com/moq-dev/moq/issues/13629) - tracking issue closed once TS finished-recording export also lands
- [Pace finished recordings from the start in MPEG-TS export](/quest/0.22.x/ts-export-finished-recording.md) - second half of [#13629](https://github.com/moq-dev/moq/issues/13629), keeping TS paced
- [Replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports](/quest/0.22.x/mux-export-catalog-history.md) - shares the `ExportSource::caught_up` pattern and adds catalog history replay for unbounded container exports
- [Change moq_rtmp Push and Export delay to Option for source-sized default](/quest/0.23/rtmp-export-source-delay.md) - RTMP export still uses source-sized auto delay (`with_auto_delay`)
- [moq-dev/moq#13631](https://github.com/moq-dev/moq/pull/13631) - precedent making `fmp4`, `mp4`, `h264`, and `h265` read from the start unless `--max-delay` is set
