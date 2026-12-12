# [XS] Seal frame u32::MAX in moq-e2ee and reject trailing-dot qmux subprotocols

## Goal

Allow `moq-e2ee` to seal frame index `u32::MAX` without changing `Producer::next_frame(&self) -> u32`'s published signature, and reject trailing-dot QMux subprotocols (`qmux-VV.`) in both `rs/qmux` and `js/qmux`.

Non-goals: reordering JS `moq-e2ee` `oversize`-vs-`identity` checks, or changing `Producer::next_frame()` to `u64` during `phase = "additive"`.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11188](https://github.com/moq-dev/moq/issues/11188)): ✅ keep `Producer::next_frame(&self) -> u32` in `0.22.0` (tracking exhaustion internally as `Option<u32>`) so `moq-e2ee` passes `just api-diff --deny` against published `moq-e2ee 0.0.28`, and update open PR [moq-dev/moq#11209](https://github.com/moq-dev/moq/pull/11209) to match (rejected: bumping `moq-e2ee` to `0.1.0` since `sh/api-diff/run.sh` checks every published crate with `--release-type minor`; splitting `moq-e2ee` into `0.23`).

- **Open PR in flight:** [moq-dev/moq#11209](https://github.com/moq-dev/moq/pull/11209) already fixes both bugs with tests across `rs/moq-e2ee/src/group.rs`, `rs/qmux/src/alpn.rs`, and `js/qmux/src/session.ts`.
- Adjust PR `#11209`'s `rs/moq-e2ee/src/group.rs` change so `Producer` stores `next_frame: Option<u32>` (`None` once frame `u32::MAX` is sealed, avoiding a parallel `exhausted: bool` flag per `REVIEW.md`), keeping `pub fn next_frame(&self) -> u32` returning `self.next_frame.unwrap_or(u32::MAX)` (documenting that once frame `u32::MAX` is sealed, `next_frame()` saturates at `u32::MAX` and further `write_frame` calls return `Err(Error::Identity)`), and change `Addresses #11188` to `Closes #11188` (deleting this quest when `#11209` lands).
- Verify `cargo nextest run -p moq-e2ee -p qmux`, `bun test` in `js/qmux`, and `just api-diff --deny rust js`.

Public API: none (`next_frame` stays `u32`). Wire: conforms to published `moq-e2ee` (`u32::MAX` valid) and `qmux-websocket` (`Subprotocol = Version [ "." ALPN ]`).

## Closes

- [#11188](https://github.com/moq-dev/moq/issues/11188)
