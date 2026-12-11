# [S] Delete rs/moq-transcribe after moving it to moq.pro

## Goal

Remove `rs/moq-transcribe` from the `moq` workspace, lockfiles, Nix files, docs, and release automation once `moq-dev/moq.pro` has adopted it.

Non-goals: removing structured `transcript` text track support from `hang`, `js/hang`, `js/watch`, or `moq-mux` (those remain format-level capabilities independent of any STT vendor).

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` feature audit): ✅ move `rs/moq-transcribe` to `moq-dev/moq.pro` because it is vendor-specific (Deepgram Nova-3 over WebSocket) and has zero consumers in `moq` (rejected: wiring it into `moq-cli`; keeping it as-is in `moq`). The `moq.pro` adoption issue is [moq-dev/moq.pro#6138](https://github.com/moq-dev/moq.pro/issues/6138). Placed in `0.23` because `moq-transcribe` is published at `0.22.0` in workspace `default-members`.

Steps:
- Delete `rs/moq-transcribe/` and remove it from `Cargo.toml` (`default-members`), `Cargo.lock`, `rs/Cargo.nix`, `rs/workspace-hack/`, `sh/dispatch.sh`, `.github/workflows/`, `doc/`, and `BREAKING.md`.
- Keep structured `transcript` text rendition types in `rs/hang` and `js/hang`, and keep CEA-608/708 caption import/export in `rs/moq-mux` (tracked in [caption-export](/quest/m3/caption-export.md)).
- Run `just check`.

Public API: breaking removal of published crate `moq-transcribe`. Wire: none.

## Waiting

- moq-dev/moq.pro: adopt `rs/moq-transcribe` in [moq-dev/moq.pro#6138](https://github.com/moq-dev/moq.pro/issues/6138) (or confirm git-history copy is sufficient) before deleting it from `moq`. Check: issue `#6138` closed or copied into `moq.pro`.
