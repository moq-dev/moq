# [M] Remove unnecessary cold-start and fixed-floor playout latency for pulled Output::Pcm

## Goal

Pulled `Output::Pcm` under `Delay::Auto` on a clean link adds only the measured
jitter target plus one mix block, pinned by a mock-clock test.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny`
passes) and zero wire changes; keep Rust (`rs/moq-mux/src/estimate.rs`) and JS
(`js/hang/src/container/jitter.ts`) bit-identical to
`doc/concept/audio-jitter/SPEC.md` and its conformance corpus; preserve hardware
speaker output-latency accounting (`Output::Speaker`).

## Plan

### Root cause (verified against current source)

1. **`MIN_LATENCY` and `LEAD` do not cause the `Delay::Auto` latency.**
   - `MIN_LATENCY` (`50 ms`, `rs/moq-audio/src/playout.rs:69`): `stream.latency`
     (`playout.rs:257, 312, 678`) is ignored by `Mix::sink`
     (`rs/moq-audio/src/playout/mix.rs:45-57`); `Channel::set_latency` is a
     no-op (`rs/moq-audio/src/playout/output.rs:76-79`);
     `Channel::output_latency()` returns `None` (`playout/output.rs:84`). Under
     `Delay::Auto` (`estimate == true`), `audible(delay, None)`
     (`playout.rs:345-351`) computes `delay.saturating_add(device.unwrap_or_default())`,
     so `output = 0` and `MIN_LATENCY` never enters `presentation`. `cap`
     (`playout.rs:331-336`) and `receive`'s `delay` (`playout.rs:501`) only size
     write-ahead, observation, and skip budgets.
   - `LEAD` (`50 ms`, `rs/moq-audio/src/playout/mix.rs:13`): used only in
     `Channel::room() = bus::REACH - LEAD = 150 ms` (`mix.rs:158-160`), capping
     write-ahead depth without delaying `due`.
   - `Phase::Fresh` padding (`rs/moq-audio/src/playout.rs:822-860`) plus
     `Channel::due` (`mix.rs:116-148`) places frame 0 at
     `position(due(0)) = arrival + schedule.delay()`, adding zero latency beyond
     `presentation.due`. `moq-watch::audio::drive`
     (`rs/moq-watch/src/audio.rs:14, 198-215`) advances the bus in `BLOCK = 10 ms`
     steps (`block.position` is sample-exact; wall-clock `Pcm::read()` adds at
     most one `10 ms` mix block).

2. **Actual cause of the ~110–120 ms clean-link `Delay::Auto` latency: the shared
   jitter estimator's cold-start prior (`doc/concept/audio-jitter/SPEC.md`,
   `rs/moq-mux/src/estimate.rs`, `js/hang/src/container/jitter.ts`).**
   - **Cold-start prior (`estimate.rs:195-197, 369-370, 567-579`):**
     `Estimator::new` seeds `histogram[i] = 0.5^(i+1)` (`prior = 1.0`), whose
     95th percentile (`QUANTILE = 0.95`) falls in bucket 4
     (`0.5 + 0.25 + 0.125 + 0.0625 = 0.9375 <= 0.95`), giving
     `measured = 100 ms` plus one codec frame (`120 ms` for 20 ms Opus;
     `100 ms` for frameless raw PCM). At `RESAMPLE = 500 ms` and
     `FRESH_MAX = 0.1`, a clean 1x stream holds `120 ms` for 1.5 s (frames
     `0..75` in `doc/concept/audio-jitter/paced.json`) and takes 5.0 s (10
     folds, frame `250`) to reach `40 ms`, plus ~1 s of WSOLA catch-up
     (`CAP = 0.1` in `rs/moq-audio/src/stretch.rs:6`).
   - **Faster-than-real-time `lookahead` bursts (e.g. `moq-dev/bench`
     `voice-moq-native` pulling 20 ms Opus with `lookahead = 30 s` at 6x TTS
     speed):**
     - Because `RESAMPLE = 500 ms` measures arrival time, a 3 s reply arriving
       at 6x completes in 500 ms (0 closed intervals) and an 8 s reply closes at
       most 2 intervals (`prior = 0.8017`, tail `0.0501 > 0.05`), keeping
       `target()` at `120 ms` for the entire reply.
     - Note: `Estimator::joining()` (`rs/moq-mux/src/estimate.rs:463`,
       `SPEC.md` "The join's backlog") also treats intervals where
       `oldest + fastest < joined` as join backlog (`k + 1 < S` for an `S`-times
       faster-than-real-time stream), so a 6x burst stays on the cold-start
       prior until it ends. Do **not** rewrite `joining()`: a relay draining
       cached join backlog at 6x and a TTS burst at 6x produce identical
       `(arrival, media)` traces until the live edge appears (`SPEC.md:317`),
       and folding real join backlog measures 250–760 ms late for a 20 s
       half-life (`SPEC.md:319-323`). Because the cold-start prior alone places
       the first sample of a burst, lowering the prior fixes the latency without
       reopening `joining()`.
   - **Steady-state stretch cushion note:** with `stretch > 0`
     (`DEFAULT_STRETCH = 200 ms`), `stretch::decide`
     (`rs/moq-audio/src/stretch.rs:88-96, 104`) keeps
     `cushion = 2 * hop + read = 30 ms` (10 ms hop + 10 ms mix block). 20 ms
     Opus (`40 ms` steady target) converges to `40 ms`; frameless raw PCM
     (`20 ms` steady target) settles near `30 ms` unless `stretch = 0`, as
     `SPEC.md` specifies. (Note also that browser rows in `moq-dev/bench#76`
     include speaker delay while native PCM rows do not.)

3. **Separate real bug found under `Delay::Fixed(< 50 ms)` on `Output::Pcm`:**
   - Under `estimate == false` (`Delay::Fixed(d)` with `d < 50 ms`),
     `audible(delay, device)` (`rs/moq-audio/src/playout.rs:348`) falls back to
     `delay.max(device.unwrap_or(MIN_LATENCY)) = 50 ms` because
     `Channel::output_latency()` returns `None` (conflating a device-less `Mix`
     with a speaker that has not yet reported). That silently adds
     `output = 50 ms - d` onto `presentation` for `Output::Pcm`, and
     `rs/moq-watch/src/media.rs:1013` floors `decode.delay.max` at
     `MIN_LATENCY`.

### Settled decision

- ✅ Revise the shared `audio-jitter` cold-start prior across `SPEC.md`, Rust,
  JS, and the conformance corpus (tighten the cold-start seed while keeping
  `joining()` unchanged and keeping `0.5^(i+1)` as a separate upward
  idle-relaxation prior), plus fix `Channel::output_latency()` for
  `Delay::Fixed(< 50 ms)` on `Output::Pcm` and add mock-clock tests
  (rejected: keeping the 100 ms cold-start prior unchanged; lowering the
  cold-start seed only for `lookahead > 0`).

### Implementation steps

1. **Update the shared `audio-jitter` cold-start prior across spec, Rust, JS,
   and conformance corpus:**
   - Revise `doc/concept/audio-jitter/SPEC.md` and
     `doc/concept/audio-jitter/reference.ts` to tighten the cold-start seed
     (e.g. a faster-decaying geometric prior whose 95th percentile starts at
     1–2 buckets, `20–40 ms`, instead of 5 buckets / `100 ms`, while keeping
     `FRESH_MAX = 0.1` for rapid upward adaptation once the first non-join
     interval closes). Keep `joining()` unchanged. Keep the existing `0.5^(i+1)`
     distribution as a separate idle-relaxation target for undeclared gaps so
     idle intervals still relax upward (`SPEC.md:715-718`) rather than dropping
     a jittery link's target downward.
   - Regenerate `doc/concept/audio-jitter/*.json` via
     `bun doc/concept/audio-jitter/corpus.ts`.
   - Mirror the exact IEEE-754 arithmetic in `rs/moq-mux/src/estimate.rs` and
     `js/hang/src/container/jitter.ts`, updating `rs/moq-audio/src/jitter.rs`,
     `js/hang/src/container/jitter.test.ts`, and
     `js/watch/src/audio/replay.test.ts` (including verifying jittery-link
     replay behavior against the updated cold-start prior).

2. **Remove the bogus `MIN_LATENCY` floor on device-less `Output::Pcm`:**
   - Implement `Sink::output_latency()` on `playout::Channel`
     (`rs/moq-audio/src/playout/mix.rs`) returning `Some(Duration::ZERO)` so
     `audible(delay, Some(Duration::ZERO))` honors `Delay::Fixed(< 50 ms)` on
     `Output::Pcm` while `playback::Sink` keeps the `MIN_LATENCY` floor until
     its device reports.
   - Skip the `MIN_LATENCY` floor on `decode.delay.max` for `Output::Pcm` in
     `rs/moq-watch/src/media.rs:1011-1014`, and clarify
     `rs/moq-watch/src/player.rs:43-44` that `MIN_LATENCY` applies to
     `Output::Speaker`.

3. **Pin clean-link `Output::Pcm` playout latency with mock-clock tests:**
   - Add deterministic `#[tokio::test(start_paused = true)]` tests in
     `rs/moq-watch/src/player/test.rs` (and `rs/moq-audio/src/playout/tests.rs`)
     covering `Output::Pcm` on a clean link:
     - `Delay::Auto` with 1x real-time 20 ms framed audio (cold start and steady
       state): first sample and steady-state samples land at the estimator's
       measured target (`block.position` exact, wall-clock `Pcm::read()` within
       one `10 ms` `BLOCK`).
     - `Delay::Auto` with `lookahead = 30 s` and 6x faster-than-real-time burst
       (matching `voice-moq-native`): first-sample latency matches the updated
       cold-start target rather than `100 ms + frame`.
     - `Delay::Fixed(Duration::from_millis(20))` with `stretch = Duration::ZERO`:
       audio plays at `20 ms` (not floored at `50 ms`).

4. **Verification:**
   - Run `just check`, `just api-diff --deny`,
     `bun test doc/concept/audio-jitter/ js/hang/src/container/jitter.test.ts js/watch/src/audio/replay.test.ts`,
     and `cargo test -p moq-mux -p moq-audio -p moq-watch`.

Public API: none (behavior-only; passes `just api-diff --deny`). Wire: none.

## Closes

- [#13598](https://github.com/moq-dev/moq/issues/13598)

## Related

- [Implement the moq-agent Rust crate](/quest/0.23/agent/rust.md) - faster-than-real-time voice agent producer whose native listeners pull PCM with lookahead
- [Remove avoidable startup and poll latency in moq-video, moq-transcode, and moq-audio](/quest/0.24/native-media-startup-and-poll.md) - sibling native media latency work (leaves jitter-buffer targets out of scope)
