# [M] Video warmup returns to the catalog and the players

## Goal

A video rendition can declare `warmup` again, as an unpublished next-version (`hang-05-wip` / per-entry `version`) feature after `moq-hang-04`, and every player plays such a rendition through one decoder: `@moq/watch`, `moq_video::decode`, `moq play`, `moq-gst`, and the bindings join one group earlier and hide the warmup after each join or skip. The entry carries the bumped `version` so a `0.22` player skips it instead of mis-decoding it, and `hang` does not publish `VERSION = 5` in a release cut until [browser-compat](/quest/m4/intra-refresh/browser-compat.md) passes on Firefox and Safari.

## Plan

Decided 2026-11-16 (maintainer, `/quest-plan` of the pre-cut audit): video `warmup` left `hang-04` and the players' path was deleted before the cut ([moq-dev/moq#8857](https://github.com/moq-dev/moq/pull/8857) had landed it on 2026-11-15; [moq-dev/moq#8960](https://github.com/moq-dev/moq/pull/8960) removed it), because no producer wrote the field, Firefox and Safari had never run it, an HEVC refresh rendition fails in Chromium, and a `0.22` player claiming to read it would mis-decode later renditions.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ untangle the Firefox/Safari verification gate from [dual-decoder](/quest/m4/intra-refresh/dual-decoder.md) into [browser-compat](/quest/m4/intra-refresh/browser-compat.md), and guard `VERSION = 5` explicitly so a release cut from `main` cannot ship players claiming `hang-05` support before Firefox and Safari pass.

- Restore from history, not from scratch: read [moq-dev/moq#8857](https://github.com/moq-dev/moq/pull/8857) (one decoder, container consumer warmup reach, `Recovery` hold, Chromium recovery-point SEI) and its inverse [moq-dev/moq#8960](https://github.com/moq-dev/moq/pull/8960), then re-apply cleanly against `main`.
- Raise the entry's `version` (`Entry::version` in `rs/hang` and `videoVersion` in `js/hang`), not the root's, so older players keep playing other renditions.
- **Publication guard before `browser-compat.md` passes:** keep the bumped `hang` version gated (for example behind an opt-in feature/flag or unpublished `-wip` guard, never raising released players' advertised `VERSION = 5` on `main` unconditionally) until [browser-compat](/quest/m4/intra-refresh/browser-compat.md) verifies real Firefox and Safari playback, preventing a repeat of `#8960`. Until then, draft text and `doc/lib/js/watch.md` name Chromium only.
- Audio `warmup` never left; reuse `moq_mux::container::Playout` and the JS consumer's `warmup` reach as they are.

Tests: restore the `#8857` tests (cold join and skip of a warmup rendition each show one clean picture after warmup in browser and `moq_video::decode`).

Public API: additive in Rust, JS, and bindings (video `warmup` field and decoder handling). Wire: next hang catalog entry version (held unpublished until [browser-compat](/quest/m4/intra-refresh/browser-compat.md) passes).

## Related

- [Verify Firefox and Safari warmup compatibility](/quest/m4/intra-refresh/browser-compat.md) - clears the publication gate for `VERSION = 5` once [h264-import](/quest/m4/intra-refresh/h264-import.md) lands
