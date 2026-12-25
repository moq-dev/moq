# [M] Split Rendition from the raw moq-mux Producer

## Goal

The catalog-published track and the raw one are separate types in `moq_mux::container`: `Rendition<C, R>` owns the catalog entry and `Producer<C>` has no config parameter. `reconfigure` and the full-field constructor exist once, and the `catalog::Published` marker trait is gone.

Non-goals: wire changes; the `Consumer` side ([one-step subscribe](/quest/0.23/mux-consumer-subscribe.md)); an `ExportSource::new(MediaSpec)` constructor, dropped on 2026-12-25 with the spike's piece 4.

## Plan

Decided 2026-12-25 (maintainer, on the closed spike [moq-dev/moq#13991](https://github.com/moq-dev/moq/pull/13991)): ✅ keep piece 3, the `Rendition` split, as a `0.23` breaking quest.

Correction, found planning this quest: the spike argued that `Producer::modify` on a raw producer compiles and then fails with `NotPublished`. It doesn't compile on `main`: `set`, `set_bitrate`, and `modify` need `R: catalog::Published`, which `()` lacks (`rs/moq-mux/src/catalog/tracks.rs:129`). So the split rules out no misuse, and what is left is the simpler types above. `## Waiting` asks whether that still earns a breaking change.

Port `rs/moq-mux/src/container/rendition.rs` from `refs/pull/13991/head`:

- `Producer<C>` loses its `R` parameter and its `set`, `set_bitrate`, `modify`, and `reconfigure` methods. `Rendition<C, R>` owns them, along with the catalog entry.
- The video and audio copies of `reconfigure` and the second full-field constructor collapse into one of each.
- `Finished` loses `R`, and `catalog::Published` is deleted. `RenditionConfig` requires `Clone + Send`.
- `Rendition` derefs to `Producer` read-only. A `DerefMut` would let writes skip catalog measurement, so it forwards the writing methods explicitly (about a dozen).
- `Error::NotPublished` stays for a rendition reserved before its config is known, such as lazy H.264.

The spike changed only type names in callers, across 27 files.

Verify: the existing reconfigure and catalog tests, `just check`, and `just test interop --all`.

Public API: breaking in `moq-mux` (`Producer<C, R>` splits into `Producer<C>` and `Rendition<C, R>`, `Finished` loses `R`, `catalog::Published` removed, `RenditionConfig` gains `Clone + Send`). Wire: none.

## Waiting

- Maintainer: is the `Rendition` split still worth a breaking `moq-mux` change? You approved it on [moq-dev/moq#13991](https://github.com/moq-dev/moq/pull/13991), which said it turns a runtime `NotPublished` failure into a compile error. `main` already refuses that at compile time.
  - Drop the split and share `reconfigure` through a private helper (Recommended) - removes the duplicate code with no migration for `moq-mux` users
  - Keep the split - clearer types without the `R = ()` default or the marker trait, for a rename across 27 files here and in every outside user of `Producer<C, R>`

## Related

- [Hold Producer group state in one phase enum](/quest/0.22.x/mux-producer-phase-enum.md) - the other kept half of the spike's `Producer` work
- [One-step Consumer::subscribe](/quest/0.23/mux-consumer-subscribe.md) - the spike's kept `Consumer` piece
