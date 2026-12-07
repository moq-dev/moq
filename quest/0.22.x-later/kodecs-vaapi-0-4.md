# [S] Adopt kodecs-vaapi 0.4 in moq-video

## Goal

`moq-video` adopts `kodecs-vaapi` 0.4 so VA-API decode distinguishes codec errors from export errors and downloads queued pictures on `flush_exported` fallback without losing frames.

Non-goals: changing non-VA-API video backends.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10812](https://github.com/moq-dev/moq/issues/10812) (upstream [moq-dev/kodecs#184](https://github.com/moq-dev/kodecs/pull/184)).

Root `Cargo.toml:146` currently pins `kodecs-vaapi = "0.3.0"`. Upgrading to `0.4` updates:
- `rs/moq-video/src/encode/backend/vaapi.rs`: `encode::Config` is a plain struct literal again (no `Config::new` / `#[non_exhaustive]`).
- `rs/moq-video/src/frame/vaapi.rs`: `Display` is a cheap-clone handle without `Arc` in its signatures.
- `rs/moq-video/src/decode/backend/vaapi.rs`: handle `DecodeExportedError::Decode` as a codec error even before the first exported picture (instead of flipping to `Export::Downloading` on a corrupt first access unit), call `flush()` after a failed `flush_exported` to download queued pictures instead of returning `Ok(())` with them still queued, and remove the obsolete "Losing the pictures of the call that found out" doc comment.

Verify `kodecs-vaapi 0.4` is published on crates.io (`cargo info kodecs-vaapi`), regenerate `nix/Cargo.nix`, and run VA-API tests on a Linux host with VA-API if available.

Public API: none (`kodecs-vaapi` is internal to `moq-video`). Wire: none.

## Closes

- [#10812](https://github.com/moq-dev/moq/issues/10812)
