# [S] Drop moq-tokio dependency from moq-rtsp and unify Client::pull

## Goal

Remove `moq-rtsp`'s dependency on `moq-tokio` (currently pulled solely for `RedactedUrl`, dragging in `kuic`, `reqwest`, and `mdns-sd` for an RTSP gateway that never speaks QUIC) and unify `Client::pull` + `Client::pull_finished` into one cohesive API with an explicit completion/outcome mode instead of two parallel entry points.

Non-goals: changing RTSP/RTP/RTCP wire parsing or `moq-mux` codec importers.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ drop `moq-tokio` from `moq-rtsp` (reusing `moq_net::url` / lightweight URL redaction without `moq-tokio`) and unify `Client::pull` / `Client::pull_finished` into one API in `0.23.0` (rejected: keeping `moq-tokio` as a dependency of `moq-rtsp` just for URL formatting; keeping duplicate `pull` / `pull_finished` methods).

Steps:

1. **Drop `moq-tokio` from `rs/moq-rtsp/Cargo.toml`**:
   - Replace `moq-rtsp`'s `moq_tokio` URL-redaction use with `moq_net` (or local zero-alloc RTSP redaction matching `rs/moq-rtsp/src/error.rs`, ensuring multi-delimiter RTSP URLs with credentials cannot leak).
   - Remove `moq-tokio` from `rs/moq-rtsp/Cargo.toml` normal `[dependencies]` and verify `cargo tree -p moq-rtsp -e normal` drops `moq-tokio`, `kuic`, `reqwest`, and `mdns-sd`.
2. **Unify `Client::pull` and `Client::pull_finished` (`rs/moq-rtsp/src/`)**:
   - Collapse `Client::pull` and `Client::pull_finished` into one method returning a clean outcome or taking one config option, removing the duplicate wrapper and any redundant error variants.
3. **Update callers and verify**:
   - Update `rs/moq-cli` and `rs/moq-rtsp` tests, regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
   - Mark the PR title with `!`, document the unified `Client::pull` signature under `## Impact`, and run `just check`, `just rs features`, and `just api-diff`.

Public API: breaking in `moq-rtsp` (unified `Client::pull`, removing `Client::pull_finished` and `moq-tokio` dependency). Wire: none.
