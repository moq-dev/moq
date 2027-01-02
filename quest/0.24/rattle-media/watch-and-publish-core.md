# [M] Rewrite moq-watch and moq-publish headless player/publisher cores in native Rattle

## Goal

Build on `rattle/playout_clock` ([rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)) to move the complete headless player (`rs/moq-watch/src/{player,playback,media,select,timeline,buffer,window}.rs`) and broadcast publisher (`rs/moq-publish` from [publish-crate.md](/quest/0.24/mobile-sdk/publish-crate.md), including simulcast video bandwidth allocation, ABR rendition selection/backoff, mute/visible/idle lifecycle, rotation updates, and catalog sync) state machines into single-source `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_watch`, `rattle/moq_publish`), emitting Rust via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`) and sharing ABR/selection/publish logic with `js/watch` and `js/publish` via `snek js` (`mir2llvm` `wasm32`).

Non-goals: moving platform camera/mic/GPU/audio-device capture or playback I/O here (handled in [audio-bus-and-playout.md](/quest/0.24/rattle-media/audio-bus-and-playout.md), [audio-dsp-processing.md](/quest/0.24/rattle-media/audio-dsp-processing.md), [video-abr-and-geometry.md](/quest/0.24/rattle-media/video-abr-and-geometry.md), [video-encode-pipeline.md](/quest/0.24/rattle-media/video-encode-pipeline.md), [video-decode-pipeline.md](/quest/0.24/rattle-media/video-decode-pipeline.md), and [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md)); breaking published `moq-watch`/`moq-publish` or `@moq/watch`/`@moq/publish` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ move the full `moq-watch` and `moq-publish` state machines into single-source native Rattle so Rust (`mir2rs`), browser JS (`snek js`), and `snek ffi` (`py/`, `cpp/`, `c/`) all execute one proven player/publisher brain with zero hand-written Rust/TS drift (rejected: leaving `rs/moq-watch` and `rs/moq-publish` as hand-written Rust crates wrapped by `moq-ffi`).

### Steps

1. **Build and prove `rattle/moq_watch` and `rattle/moq_publish`:**
   - Implement `#![never_panics]` `#![total]` sans-IO state machines over `rattle/playout_clock` and `rattle/hang_catalog`: ABR rendition scoring and upgrade-backoff (`0.22.0/watch-abr-upgrade-backoff.md`), audio/video track selection, timeline/DVR windowing, simulcast bandwidth allocation (`0.22.0/send-bandwidth-headroom-and-floor.md`), adaptive video resolution scaling (`0.23.x/adaptive-video-resolution/`), and mute/rotation/catalog update planning.
   - Prove bounded rendition tables, non-thrashing ABR hysteresis, and monotonic timeline invariants in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut Rust and JS hosts over and delete duplicated logic:**
   - Wire std-only zero-`build-dep` `build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`) into `rs/moq-watch` (and `rs/moq-publish` if already extracted by `publish-crate.md`; otherwise directly inside `rs/moq-cli`'s publish core until extracted) and delete superseded hand-written Rust player/publisher state machines.
   - Cut `js/watch` and `js/publish` ABR/selection/simulcast policy modules over via `snek js` (`mir2llvm` `wasm32`) where shared, deleting duplicated TypeScript policy code.
3. **Trust boundary & verification:**
   - Document proven (64-bit MIR) vs tested (`mir2rs`, `snek js`, media I/O drivers) boundaries in `rs/moq-watch/README.md` and `js/watch/README.md`.
   - Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-watch`, `just js fast watch`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - single-source native Rattle player/publisher state machines and 64-bit MIR proofs

## Required

- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - foundational `rattle/playout_clock` crate that `rattle/moq_watch` builds on
- [Consolidate hang catalog validation and frame framing into single-source rattle/hang_catalog](/quest/0.24/rattle-hang-catalog.md) - catalog validation and framing core shared by `rattle/moq_watch` and `rattle/moq_publish`

## Related

- [Extract reusable rs/moq-publish capture and publisher crate](/quest/0.24/mobile-sdk/publish-crate.md) - companion `moq-publish` crate surface
- [Adopt pure-Rattle async drivers in snek ffi and rewrite moq-gst as a direct mir2llvm C-ABI plugin](/quest/parked/rattle-native-exit/ffi-pure-rattle-and-gst-plugin.md) - exposes `rattle/moq_watch` and `rattle/moq_publish` natively through `snek ffi`

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
