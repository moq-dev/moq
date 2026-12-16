# [M] Fix shared sync clock deadband, underflow clamping, and active-audio rise easing

## Goal

Update the shared A/V sync clock and conformance corpora identically across
`doc/concept/audio-jitter.md`, `js/watch/src/sync.ts`, `rs/moq-mux/src/sync.rs`,
and `js/hang` / `rs/moq-audio` so:
1. High speaker `outputLatency` (e.g. 250 ms Bluetooth A2DP) and catalog `delay`
   never inflate `follow()`'s lasting-step deadband.
2. Pre-boot arrival underflow never invents future deadlines after adding delay.
3. Active-audio `"auto"` rises above the stretch bound avoid multi-second A/V
   lip-sync drift while preserving `#11827`'s 500 ms cold-unmute Bluetooth
   easing and distinguishing device-latency compensation from network rises.
4. Reproducible WSOLA silence-hop echo and switch-during-join estimator parity
   are covered by shared conformance vectors.

Non-goals: implementing native 90% video-only easing before browser skew/freeze
measurements confirm its benefit, or breaking wire formats.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`):
- ✅ Introduce one atomic `moq_mux::sync::Track::set_delay(Delay)` setter taking
  `Delay { network, extra }` (deriving total presentation delay as
  `network + extra` so `total < network` is unrepresentable and avoiding a
  name collision with `moq_mux::estimate::Target`), deprecate
  `set_target(Duration)` via `#[deprecated]` (mapping the legacy value to
  `Delay { network: d, extra: ZERO }`), and mirror symmetrically in JS `Sync`
  (rejected: two racy setters; `{ network, presentation }` allowing
  `presentation < network`; hiding output/catalog delay inside `received`).
- ✅ Preserve `#11827`'s 500 ms cold-unmute easing while capping active-audio
  rises at the effective stretch bound (including zero), distinguishing
  device-latency increases from network rises.

Changes and conformance tests:

- **Atomic `sync::Delay { network, extra }` & step deadband (`doc/concept/audio-jitter.md:550-567`, `clock/corpus.json`, `js/watch/src/sync.ts:221`, `rs/moq-mux/src/sync.rs:70-95, 220, 349`):**
  - Add `moq_mux::sync::Delay { pub network: Duration, pub extra: Duration }` and `Track::set_delay(Delay)` (permanent name; total presentation delay is `network + extra`), and mark `set_target(Duration)` `#[deprecated]` (mapping to `Delay { network: d, extra: Duration::ZERO }` so `quest/0.23/remove-deprecated-apis.md` picks it up automatically in `0.23`).
  - Compute `network` and `extra` (catalog + output latency) separately in JS (`js/watch/src/audio/decoder.ts`, `js/watch/src/video/playhead.ts:18`) and Rust (`rs/moq-audio/src/playout.rs:377, 680-683`, `rs/moq-cli/src/play/video.rs:217`, plus updating `rs/moq-video/src/decode/consumer.rs:261` docs and `rs/moq-video/src/decode/consumer/test.rs:1435`).
  - Base `follow()`'s half-delay deadband on `network` alone, specify mixed-track and fixed-delay behavior in `doc/concept/audio-jitter.md`, and add high-`outputLatency` and mixed-track cases to `doc/concept/audio-jitter/clock/corpus.json`.
- **Underflow saturation order (`rs/moq-mux/src/sync.rs:109-114, 300-302`):**
  - Apply `delay` *before* final saturation to `Instant::ZERO` (clamping a negative arrival to zero and then adding 250 ms still invents a future deadline).
- **Active-audio vs cold-unmute rise easing (`doc/concept/audio-jitter.md:631-638`, `js/watch/src/sync.ts:354-396`):**
  - Preserve `500 ms` video easing while no audio is sounding yet (Bluetooth cold unmute, `#11827`).
  - For active audio, cap 90% video rise easing at the effective stretch bound (including zero), using the outstanding rise. Distinguish device-latency increases (which `buffer.ts:508-530` compensates and can cancel a target increase) from network rises, record whether audio was established at the start of the transition, preserve that classification through initial packet refinements, and test speaker-vs-video skew and freezes.
  - Keep native audio deadlines and subscription timing immediate; add native video-only easing in a follow-up only if these measurements show it is needed.
- **Shared estimator & WSOLA silence-hop conformance (`js/hang/src/container/jitter.ts:258-272`, `rs/moq-mux/src/estimate.rs:88-109`, `js/watch/src/audio/stretch.ts`, `rs/moq-audio/src/stretch.rs`):**
  - Add a shared switch-during-join test case before changing `Jitter.fork()` because `estimate.rs:88-109` deliberately carries the same pending interval; keep JS and Rust identical on the corpus.
  - Guard WSOLA silence-hop slowdowns (`power === 0`, `shift < 0`) so slowing down during silence never echoes preceding speech tails, with a shared conformance case in `doc/concept/audio-jitter/stretch/corpus.json`.

Public API: additive (`moq_mux::sync::Delay { network, extra }` and `Track::set_delay(Delay)`; deprecates `set_target(Duration)` via `#[deprecated]`). Wire: none.

## Related

- [Capture real-speech/music listening baseline and build post-render click detector](/quest/0.22.0/audio-playout-fixes/verification-and-listening.md) - exercises speaker-vs-video unmute and transition behavior
- [Fix browser audio playout correctness, clicks, and clock lifecycle](/quest/0.22.0/audio-playout-fixes/browser-playout.md) - browser consumer of `Sync`
- [Fix native Rust audio ring, resampler, clicks, backlog, and device bugs](/quest/0.22.0/audio-playout-fixes/native-playout.md) - native consumer of `moq_mux::sync`
