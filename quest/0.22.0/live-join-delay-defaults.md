# [M] Fix live-join Delay defaults and superseded join-group startup buffering

## Goal

Close [#13269](https://github.com/moq-dev/moq/issues/13269) in `0.22.0` with a pure consumer-side fix, zero `moq-lite-07` wire changes, and zero breaking public API changes (`phase = "additive"`, passing `just api-diff --deny`): stop collapsing unset `min` into `max` (`self.min.or(self.max)`) so max-only live readers send absent `Min Age` (`min: None`) with newest-first (`Descending`) while readers with a playout delay (`min > 0`) give `max` wire/startup headroom above `min` without widening steady-state video stall timeouts, buffer an already-superseded join group (`n-1`) until `GROUP_END` before emitting it (whether superseded by a held successor or a higher reported `largest`) so an `OLD` eviction discards partial `n-1` cleanly and starts at `n` from frame 0 on any relay version, and judge finished join groups by their end in `start_skip` for unpaced exports while keeping paced max-only players bounded by their first-frame latency invariant.

Boundaries and non-goals: leave `moq-lite-07` wire semantics and framing untouched in `0.22.0` so deployed `0.22.x` peers stay compatible; do not break `just api-diff --deny`; keep `Start::Oldest` reaching back by `max` (preserving `moq-watch`'s `open_audio` `lookahead > 0` burst-join behavior for [#13367](https://github.com/moq-dev/moq/issues/13367)); leave removal of wire `Min Age` on `moq-lite-08-wip` and relay join-placement cleanup to [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md).

## Plan

Decided 2026-12-23 (maintainer, post-brainstorm on PR #13282):

- ✅ Leave `moq-lite-07` wire semantics untouched in `0.22.0` and fix [#13269](https://github.com/moq-dev/moq/issues/13269) purely on the consumer side (rejected: changing `moq-lite-07` semantics in place in `0.22.0`).
- ✅ Keep `Group Order` (`Ascending` for HoLB in order until `max_age`; `Descending` for newest-first + backfill within `max_age`); do not deprecate or remove it.

### 1. Stop collapsing unset `min` into `max` and give `min > 0` headroom

Today, a single `--max-delay 500ms` or `maxDelay = 500ms` turns into `Start::Live { min: Some(500ms), max: Some(500ms) }` with `Order::Ascending` and zero expiration headroom, so joining 333 ms into a 2 s GOP over a 60 ms RTT link places the join on `n-1` with only 167 ms left, emits ~28 frames of `n-1`, hits `OLD`, and jumps 1.8 s to `n`:

- **Rust `Delay::subscription` (`rs/moq-mux/src/container/consumer.rs:433-451`)**:
  - Stop collapsing `self.min` via `self.min.or(self.max)` (`consumer.rs:439`). When `range.start == Start::Oldest`, emit `Start::Live { min: self.min, max: self.max }` whenever `self.min.is_some() || self.max.is_some()`, leaving `(None, None)` as `Start::Oldest` history.
  - Because `moq-lite-07` interprets absent `Min Age` (`min: None`) as reaching back from oldest within `Max Age`, `decode::Start::Oldest` (`rs/moq-audio/src/decode/consumer.rs:83-88`, `rs/moq-video/src/decode/consumer.rs:430-436`) continues reaching back by `max` (preserving [#13367](https://github.com/moq-dev/moq/issues/13367)'s `moq-watch` `open_audio` `lookahead > 0` burst-join fix).
  - `Playout::warmed` (`rs/moq-mux/src/container/consumer.rs:545-552`) already keeps `min: None` unstated and widens `max` by `warmup`; update affected `Delay::subscription` unit tests in `rs/moq-mux/src/container/consumer.rs`.
- **JS `subscription` (`js/hang/src/container/consumer.ts:49-59`)**:
  - Mirror Rust: stop collapsing `const lag = delay.min ?? max` (`consumer.ts:51`). Emit `{ live: { min: delay.min ?? null, max } }` whenever `range.start === undefined && (delay.min != null || max !== null)`, keeping `{ min: null/undefined, max: null }` as history (`start: undefined`). Since JS `Range` defaults `order` to `"descending"`, max-only `@moq/hang` consumers send absent `Min Age` (`min: null`) with newest-first (`"descending"`). Update `js/hang/src/container/consumer.test.ts`.
- **Rust `ExportSource`, `moq-cli`, `moq-gst`, and binding media readers**:
  - **`rs/moq-mux/src/container/source.rs:771-775` (`ExportSource::poll_track`)**: stop using `delay.min.or(delay.max) == Some(Duration::ZERO)` to pick `Order`. When `self.delivery` is `None`, use `Order::Descending` for max-only live readers (`delay.min.is_none() && delay.max.is_some()`) and zero-min live joins (`delay.min == Some(Duration::ZERO)`), keeping `Order::Ascending` for buffered joins (`delay.min > 0`) and history (`delay.min.is_none() && delay.max.is_none()`).
  - **`rs/moq-cli/src/subscribe.rs:656,677,742-747,762,777,941-946`**: `run_fmp4`, `run_mp4`, `run_h264`, and `run_h265` already pass `Delay::default().with_min(None).with_max(self.args.max_delay)` and now send `Start::Live { min: None, max: Some(max_delay) }` with `Order::Descending`. For `run_mkv` and `run_flv` (which size `jitter::Buffer::new(delay.min.unwrap_or_default())` in `rs/moq-mux/src/container/mkv/export.rs:334` and `rs/moq-mux/src/container/flv/export.rs:547`), keep `jitter::Buffer` sized from `self.delay.min` and construct per-track `ExportSource` outside replay mode (`with_replay` at `mkv/export.rs:430`, `flv/export.rs:639`) with `self.delay.with_min(None)` (not `ExportSource::live()`, which would discard backfilled `n-1`) so MKV/FLV live subscriptions send absent `Min Age` with `Order::Descending` without zero-headroom `min == max`.
  - **`rs/moq-gst/src/source/imp.rs:1738-1743`**: keep max-only `moqsrc` (`Delay::default().with_max(max_delay)`, `min: None`) on `Order::Descending` rather than forcing `Order::Ascending` when `max_delay > 0` or `warmup > 0`.
  - **Binding media readers (`rs/libmoq/src/consume.rs:723`, `rs/moq-ffi/src/media.rs:2095`, and `MoqDelay` docs at `rs/moq-ffi/src/consumer.rs:27-50`)**: apply the same order rule so max-only readers (`delay.min.is_none() && delay.max.is_some()`) subscribe with `Order::Descending` instead of `Order::Ascending`, and update `MoqDelay` doc comments that described an unstated `min` as joining `max` behind the live edge.
- **Play-out delay readers (`min > 0`) in `@moq/watch` and `moq-watch`**:
  - Separate **wire and startup headroom** from **steady-state local video/caption stall skipping**, because video has no stretch buffer or `#starved` fallback (raising `Container.Consumer`'s steady-state `max_delay` on video would lengthen every live video group-stall freeze past when the next group is due):
  - **`js/watch/src/video/decoder.ts:899,938-941`** and **`js/watch/src/text/renderer.ts:318-326`** (non-transcript captions): when `min > 0` (keeping `"instant"` at `{ min: 0, max: 0 }`), add delivery headroom above `min` (e.g. `min + stretch`, floored to a transfer margin when `stretch == 0`) on the **wire subscription's `max`** and during startup so the first group covering `live_edge - min` neither expires with `OLD` on the relay nor gets dropped before frame 0, while keeping the steady-state local `Container.Consumer` skip budget at `min` (`sync.out.maxDelay`).
  - **`js/watch/src/audio/decoder.ts:455-481` (`#runSubscribeMaxDelay`)**: preserve `join = delay` in live mode and `join = delay + lookahead` in buffered mode (`js/watch/src/sync.ts:70-82`), keep delivery headroom above `join` on the wire subscription (`subscribeMaxDelay`) and startup skip budget whenever `join > 0` (so `floor = join` in buffered mode or `stretch == 0` / output-latency clamping never collapses wire `max` onto `join`), while preserving `#starved` steady-state recovery and leaving the local playout clock and audio ring delay unchanged at `sync.out.delay`.
  - **`rs/moq-watch/src/media.rs:918-922,941,985-989` (`open_video`, `open_audio`)**: when `min > 0` and `lookahead == 0`, add delivery headroom above `min` on the wire subscription's `max` (and startup hold) while leaving `open_video`'s steady-state local skip budget at `initial + lookahead` (mirroring `Playout`'s separate wire vs consumer budgets), and preserve `open_audio`'s `lookahead > 0` burst-join behavior and `Start::Oldest` reach for [#13367](https://github.com/moq-dev/moq/issues/13367).

### 2. Buffer superseded join group until `GROUP_END` before first emission

In `moq-mux::container::Consumer` (`rs/moq-mux/src/container/consumer.rs:859-1050`) and its JS counterpart (`js/hang/src/container/consumer.ts:1148-1290`), apply a startup completion guard before the first frame/end is emitted (`self.edge.is_none()` in Rust, `this.#edge === undefined` in JS):

- Treat the join group `g` as already superseded whenever **either**:
  1. a newer group is already held (`pending` / `#groups` contains a group with `start > current`), **or**
  2. the publisher's reported `largest` is strictly past `g` (`self.largest.is_some_and(|l| l > group.start)` via `poll_largest` / `join` at `rs/moq-mux/src/container/consumer.rs:1427-1442`, and `ordered.largest()` / `#joined` at `js/hang/src/container/consumer.ts:448-451`), which catches `Order::Ascending` joins where `n-1`'s stream opens before `n`'s stream arrives.
- While `g` is superseded before first emission, hold `g` buffered until it finishes cleanly (`GROUP_END` / `Poll::Ready(Ok(None))` in Rust, `settled === null` in JS) before emitting frame 0 of `g`.
- If `g` finishes whole within `max_buffer` and passes `start_skip`, emit `g` cleanly from frame 0 followed by `n`.
- If `g` is evicted with `OLD` or reset/aborted mid-transfer (`Failure::Lost` in Rust at `consumer.rs:992`, `settled instanceof Error` in JS at `consumer.ts:1261`), or hits `max_buffer` / `max_delay` before finishing, discard partial `g` silently (zero frames emitted, zero `Read::Gap` / `Event::Cut` because nothing was emitted yet) and advance directly to `n` from frame 0.
- If no newer group is held and `largest` is absent or `<= group.start` (the reader joined cleanly on the latest group `n`), emit frame 0 of `n` immediately with zero extra startup latency.
- Keep `Failure::Decode` / `head.fault` surfacing errors as today, and keep `Startup::Newest` (`ExportSource::live()`, e.g. `ts::Export`) unchanged.
- This guarantees zero partial-group-then-jump startup artifacts on *any* relay version and under both `Descending` and `Ascending` joins.

### 3. Fix `start_skip` for unpaced exports without breaking paced startup latency

In `rs/moq-mux/src/container/consumer.rs:907-911,1169-1215` (specifically line 1199: `newest.saturating_sub(first) <= self.max_delay.saturating_add(self.warmup)`):

- Currently, `start_skip` measures `newest - first` against `max_delay + warmup`, which causes unpaced exports (`fmp4`, `mp4`, `h264`, `h265`, `mkv`, `flv`) to download a complete 2 s GOP `n-1` whose `GROUP_END` is only 300 ms behind `newest` under `max_delay = 500ms` and immediately discard it because `first` is 2.3 s behind `newest`.
- At the same time, 1x-paced max-only readers such as `moqsrc` (`rs/moq-gst/src/source/imp.rs:1738-1743,1904-1920`, which anchors its GStreamer segment to frame 0's PTS and paces at 1x) rely on the first-frame startup bound (`consumer.rs:907-911`, `js/hang/src/container/consumer.ts:106-109`): judging by group end globally would lock `moqsrc` at `GOP + max_delay` (e.g. 2.9 s on a 2 s GOP under `max = 1s`) behind live permanently.
- Scope end-based `start_skip` to unpaced `ExportSource` readers (via a crate-internal `Consumer` setting in `rs/moq-mux`, keeping the public API unchanged): judge a finished join group `n-1` by its presentation **end** (`max_end` / `GROUP_END`, bounded by successor `next_start`, matching steady-state skipping at `consumer.rs:1125-1129` and transport `Max Age`) so completed 2 s backfill within `max_delay` is emitted whole instead of discarded, while stale backlog groups whose ends fall past `max_delay + warmup` are still skipped.
- Keep paced max-only consumers (`moqsrc` and default `Consumer` in Rust and `js/hang/src/container/consumer.ts:106-109,887-940` when `min` is unset) on the first-frame startup bound (`newest - first <= max_delay + warmup`) while preserving the reach guard (`next_start > newest - reach` when `min > 0` or `warmup > 0`, noting `Consumer::new` at `consumer.rs:607` reads absent `min` as `None`).

### 4. Verification

- **Simulated-time swept join tests (Rust and JS)**:
  - 2 s GOPs (30 fps), 60 ms RTT through a relay, sweeping joins every 100 ms across a full group boundary for `max = 500ms` and `max = 5s`: assert 0 `current group evicted` warnings, 0 missing frames, and 0 partial-group timestamp jumps across `fmp4`, `mkv`, `flv`, max-only `@moq/hang`, and `@moq/watch`.
  - Verify all startup paths: (1) when `n-1` expires with `OLD` mid-transfer while `n` is held (or while `largest > n-1` on an `Order::Ascending` join before `n`'s stream opens), partial `n-1` is discarded silently and `n` starts cleanly from frame 0; (2) for unpaced exports, when `n-1` finishes whole within `max_delay` (e.g. 2 s GOP whose end is 300 ms behind live edge under `max = 500ms`), `start_skip` keeps `n-1` and flushes `n-1` then `n` whole in order; (3) for paced max-only consumers (`moqsrc`), joining 900 ms into a 2 s GOP under `max = 1s` still skips `n-1` rather than locking 2.9 s behind live; (4) live video steady-state stalls in `@moq/watch` and `moq-watch` still skip at the playout delay rather than adding join headroom to stall freezes.
- **Slow-link bufferbloat catch-up test**:
  - Impair the link with queuing-until-drop bufferbloat (per `AGENTS.md`, no random loss) on a tight link: verify live readers catch up cleanly without repeated startup jumps or stalling behind expiring join groups.
- **Live-surface repro of [#13269](https://github.com/moq-dev/moq/issues/13269)**:
  - Run `#13269`'s `repro.sh` (`unshare -rn`, `tc netem delay 30ms`, 2 s GOP, 2.5 Mbps, 60 viewers joining every 100 ms across 3 groups) before and after across 1 relay (`--max-delay 500ms` and `--max-delay 5s`), 2 relays (`--max-delay 500ms`), and `export mkv`/`flv`: verify 0 `current group evicted` warnings, 0 missing frames, and 0 partial-group jumps.
- **Preserved regression coverage**:
  - Confirm `moq-audio` / `moq-video` `Start::Oldest` still reaches back by `max`, existing `moq-watch` lookahead tests (`lookahead_plays_through_a_blackout` at `rs/moq-watch/src/player/test.rs:722` and any [#13367](https://github.com/moq-dev/moq/issues/13367) burst-join regression test) stay green, MKV/FLV `jitter::Buffer` still holds `delay.min`, and `@moq/watch` live fixed-delay and buffered lookahead burst joins still start with full buffers / burst openings.
- Run `just check` and `just api-diff --deny`.

Public API: behavior-only (zero breaking Rust, JS, CLI, or binding signature changes; passes `just api-diff --deny`). Wire: none (`moq-lite-07` untouched).

## Closes

- [#13269](https://github.com/moq-dev/moq/issues/13269)

## Related

- [Remove wire Min Age on moq-lite-08-wip and relay join-placement state](/quest/0.23/remove-wire-min-age.md) - `0.23` breaking protocol cleanup removing wire `Min Age` and per-join upstream placement
- [#13367](https://github.com/moq-dev/moq/issues/13367) - `moq-watch` `open_audio` `lookahead > 0` burst-join issue whose `Start::Oldest` reach by `max` this quest preserves
