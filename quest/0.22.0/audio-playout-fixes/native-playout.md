# [M] Fix native Rust audio ring, resampler, clicks, backlog, and device bugs

## Goal

Fix the verified native Rust audio ring, startup PCM, resampler, click,
backlog/missing-group, and `cpal` timestamp bugs in `rs/moq-audio`, align
native `libopus` 100 ms PLC with `doc/concept/audio-jitter.md`, and enable
zero-click regression checks on controlled Rust fixtures. Non-goals: changing
`playout::Config::default()` stretch (200 ms `DEFAULT_STRETCH`; `Mix` callers
wanting exact placement set `Duration::ZERO`), changing `playout/output.rs:54`'s public `Sink::write` signature, restarting
automatically rerouted `DeviceChanged` streams, adding generic cross-crate
native-parity APIs, or FFI/mobile playout exposure (`/quest/0.22.x/media-transport-bench/watch-crate.md`).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`):
- ✅ Merge native correctness, click ramps, and demonstrated backlog/missing-group
  fixes into one coordinated workstream while deferring generic cross-crate
  parity APIs (rejected: adding post-construction continuation APIs on
  `decode::Consumer`, which uses its estimator before subscribing at
  `decode/consumer.rs:345-354`).
- ✅ Keep `libopus` 100 ms PLC and update `doc/concept/audio-jitter.md`, fading
  **only at an actual transition into residual silence** rather than an
  unconditional cutoff fade at 100 ms (since 5×20 ms packets can resume
  directly into real audio while a 60 ms packet can leave a remainder before
  100 ms).

Fixes and tests:

- **Ring, startup PCM, resampler, & device correctness (`rs/moq-audio/src/ring.rs`, `playout.rs`, `playback/`):**
  - Fix long-mute `i32` clamp brick (>12.4 h @ 48 kHz / >3.1 h @ 192 kHz) and 32-bit `f64 as usize` saturation (`ring.rs:414-435, 500, 703`).
  - Only set `shared.pushed = true` after `shared.read` is set (`ring.rs:351-355`), and preserve still-due startup PCM via bounded pre-roll or readiness at the device adapter without changing `playout/output.rs:54`'s public `Sink::write` return type, keeping genuine full-ring overflow observable (`trimmed`/`late`).
  - Reuse the existing anti-aliased sinc conversion implementation in `ring::Convert` (replacing unfiltered `rubato::PolynomialDegree::Cubic` at `ring.rs:531-538`) and include `convert.owed()` in `Producer::heard_in()`.
  - Separate physical ring capacity from target latency across `Sink::set_latency` and `Registration::rebuild()` (`sink.rs:295-307, 504-512`, `playout/output.rs:146-148`).
  - Include `padded` offset in `Consumer::fill()` `decision()` (`ring.rs:737-738, 956, 988`), skip excess comfort-noise cushion on behind-clock resume (`ring.rs:318-320, 827, 920-938`), preserve remaining callback demand for refill (`ring.rs:698, 948`) while passing the full device period to `stretch::decide` (`mixer.rs:357-383`), keep `playout::Config::default()` stretch at `DEFAULT_STRETCH` (`Mix` callers set `Duration::ZERO` for exact placement at `playout/mix.rs:55`), and fix the double-silence `PENDING` race (`ring.rs:321-339`) and 1-sample hole-fill loop (`playout.rs:756-767`).
  - Guard inverted `cpal` timestamps (`playback < callback` at `driver.rs:900-910`) and transient latency spikes without latching `Peak` for 5 s, and preserve existing `cpal::ErrorKind::DeviceChanged` handling (`driver.rs:1006-1010`).
- **Demonstrated backlog, observation, & hole fixes (`decode/consumer.rs`, `playout.rs`):**
  - Separate arrival observation (`delay + 2s`) from playback missing-group deadline so a single missing group does not stall native playback for `delay + 2s`.
  - Reuse native `Backpressure` to bound decoded PCM independently of encoded reach (`playout.rs:413`, `decode/consumer.rs:1152`), filter stale join backlog trailing the shared clock past `stretch` before writing into the sink (`doc/concept/audio-jitter.md:881-887`), and populate frame duration at the observation point (CMAF / Opus TOC / codec constant).
- **Causal de-click ramps & `libopus` PLC spec alignment (`ring.rs`, `playout.rs`, `decode/consumer.rs:795-889`, `doc/concept/audio-jitter.md:797, 863-865`):**
  - Add short causal rate-scaled de-click ramps/crossfades on underrun, refill resume, clock-lead pad, clock-snap skip, comfort-noise entry/exit, media holes, and `Command::Remove` sink drop; preserve `ComfortNoise` floor across `Registration::rebuild()`; carry hole boundaries through rendering so `Stretch` history and `ComfortNoise` exclude them.
  - Fade `libopus` PLC once only at an actual transition into residual silence (preserving fully concealed joins and declared ends), update `doc/concept/audio-jitter.md:863-865` to allow codec-native PLC when available, and update stale line 797 noting `@meowdia/stray`.
  - Enable zero-click assertions on controlled Rust fixtures using the detector in `test/audio-quality/clients/js/src/clicks.ts` (port it to Rust beside the fixtures, or score recorded fixture PCM with it), checked against the native rows of `just test audio-quality --listen`.

Public API: none. Wire: none.

## Related

- [Fix shared sync clock deadband, underflow clamping, and active-audio rise easing](/quest/0.22.0/audio-playout-fixes/sync-clock.md) - shared `moq_mux::sync` deadband and underflow fixes
- [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md) - native `pulse` audio-quality enforcement
- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - FFI/mobile playout exposure
