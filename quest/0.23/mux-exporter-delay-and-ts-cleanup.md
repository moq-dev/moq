# [M] Unify moq-mux exporter delay enum and clean up duplicate TS module paths

## Goal

Give every `moq-mux` container exporter (`flv`, `mkv`, `fmp4`, `ts`) one shared, typed `Delay` configuration enum (replacing the divergent `with_auto_delay` / `Option<Duration>` / `Duration` conventions across containers), remove duplicate `ts::{passthrough, programs, republish}` re-export paths and deprecated `decode` / `From<mpeg2ts::Error>` impls after `kodecs-mpegts` adoption, and audit/remove any unnecessary `Pacer` public surface.

Non-goals: changing wire container bytes, adopting `kodecs-mpegts` itself (done by `/quest/0.22.x/kodecs-mpegts.md`), or feature-gating container families (done by `/quest/0.23/mux-container-features.md`).

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ unify exporter delay configuration across FLV/MKV/fMP4/TS onto one shared enum, remove duplicate `ts::{passthrough, programs, republish}` paths, drop `From<mpeg2ts::Error>` and deprecated `decode` items, and audit `Pacer` in `0.23.0` (rejected: leaving four inconsistent delay config shapes and duplicate TS re-exports across `moq-mux`).

Steps:

1. **Shared exporter `Delay` enum (`rs/moq-mux/src/container/`)**:
   - Define one shared `#[non_exhaustive]` exporter delay enum (e.g., `Delay::Auto` / `Delay::Fixed(Duration)` or `Delay::Source { margin }` / `Delay::Fixed(Duration)`) in `moq_mux::container` and adopt it uniformly across `flv::Export`, `mkv::Export`, `fmp4::Export`, and `ts::Export` (removing ad-hoc `with_auto_delay` shims).
   - Adopt it for `moq_rtmp::{Push, Export}::delay` too (`Option<Duration>` until then, `None` for auto), so RTMP and container exporters present a single consistent model.
2. **Clean up `container::ts` public surface (`rs/moq-mux/src/container/ts/`)**:
   - Remove duplicate public paths `ts::passthrough`, `ts::programs`, and `ts::republish` where canonical paths already exist (one path per type).
   - Remove `impl From<mpeg2ts::Error>` (now obsolete after `kodecs-mpegts` adoption), drop the leftover `mpeg2ts` dependency from `rs/moq-mux/Cargo.toml` (regenerating `Cargo.lock` and `rs/Cargo.nix`), and remove any deprecated `decode` items.
   - Audit `ts::Pacer` (or container pacer types) and demote internal-only pacing helpers to `pub(crate)` if no external embedder needs them.
3. **Update callers and verify**:
   - Update `rs/moq-cli`, `rs/moq-srt`, `rs/moq-rtmp`, and `rs/moq-mux` tests.
   - Mark the PR title with `!`, document migration under `## Impact`, and run `just check` and `just api-diff`.

Public API: breaking in `moq-mux` (unified container exporter `Delay` enum, removal of duplicate `ts::{passthrough, programs, republish}` paths, deprecated `decode`, `From<mpeg2ts::Error>`, and internal-only `Pacer` visibility). Wire: none.

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - replaces `mpeg2ts` before deleting `From<mpeg2ts::Error>`, dropping `mpeg2ts` from `rs/moq-mux/Cargo.toml`, and cleaning up `container::ts`

## Related

- [Feature-gate moq-mux container families](/quest/0.23/mux-container-features.md) - sibling `0.23` `moq-mux` packaging cleanup
- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - repo-wide `0.23` deprecation sweep (leaves `From<mpeg2ts::Error>` and `mpeg2ts` removal here so it runs without waiting on `kodecs-mpegts`)
