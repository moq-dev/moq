# [S] Delete rs/moq-transcribe (moving to moq.pro)

## Goal

Remove unpublished `rs/moq-transcribe` from the `moq` workspace, lockfiles, Nix files, docs, and release automation before an additive cut publishes it, leaving its adoption to `moq-dev/moq.pro` ([moq-dev/moq.pro#6138](https://github.com/moq-dev/moq.pro/issues/6138)).

Non-goals: removing structured `transcript` text track support from `hang`, `js/hang`, `js/watch`, or `moq-mux` (those remain format-level capabilities independent of any STT vendor).

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` feature audit): ✅ move `rs/moq-transcribe` to `moq-dev/moq.pro` because it is vendor-specific (Deepgram Nova-3 over WebSocket) and has zero consumers in `moq` (rejected: wiring it into `moq-cli`; keeping it as-is in `moq`).

`rs/moq-transcribe` is absent from `origin/release` and has never been published to crates.io (`0.22.0` is only its local manifest version). Removing it in `0.22.0` is patch-safe and prevents an intervening `0.22.x` cut from accidentally publishing it just before retirement. [moq-dev/moq.pro#6138](https://github.com/moq-dev/moq.pro/issues/6138) records commit `2bd122260c301ae44cd49a1382bdd73d6a0d3aff` so `moq.pro` can copy the crate directly from git history without blocking removal here.

Steps:
- Delete `rs/moq-transcribe/` and remove it from `Cargo.toml` (`default-members`), `Cargo.lock`, `rs/Cargo.nix`, `rs/workspace-hack/`, `sh/dispatch.sh`, `.github/workflows/`, and `doc/`.
- Keep structured `transcript` text rendition types in `rs/hang` and `js/hang`, and keep CEA-608/708 caption import/export in `rs/moq-mux` (tracked in [caption-export](/quest/m3/caption-export.md)).
- Run `just check`.

Public API: none (never published on crates.io or `release`). Wire: none.

## Related

- [moq-dev/moq.pro#6138](https://github.com/moq-dev/moq.pro/issues/6138) - adopts `rs/moq-transcribe` and its moved roadmap in `moq.pro` from commit `2bd122260c301ae44cd49a1382bdd73d6a0d3aff`
