# [S] Fix JS moq-transport GOAWAY on leave and clean up Rust ietf/ leftovers

## Goal

JS `moq-transport` clients send an empty-URI `GOAWAY` on `leave()` matching Rust and `moq-lite`, and Rust `rs/moq-net/src/ietf/` drops dead code and fixes the `SUBSCRIBE_TRACKS` token-refusal request kind.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit): ✅ plan this small hygiene bundle in `m3` (rejected: also changing `Unroutable` -> `DOES_NOT_EXIST` decoding via `retry_interval`, since `moq-cluster` already treats every refusal as terminal; dropping all cleanups).

Caused by [moq-dev/moq#7607](https://github.com/moq-dev/moq/pull/7607) (for the `SUBSCRIBE_TRACKS` `request::Kind` typo).

Items:

1. **JS `ietf` `leave()` sends empty-URI `GOAWAY`**: `js/net/src/ietf/connection.ts` currently only sets `#phase = "leaving"` locally on `leave()` and sends no `GOAWAY` on the SETUP stream, unlike Rust `ietf/` and `moq-lite`. Send an empty-URI `GOAWAY` from client sessions on `leave()` and test it in `js/net`.
2. **Fix `SUBSCRIBE_TRACKS` token-refusal `Kind`**: `rs/moq-net/src/ietf/publisher.rs` passes `request::Kind::SubscribeNamespace` when rejecting a malformed/unauthorized token on `SUBSCRIBE_TRACKS`; add `request::Kind::SubscribeTracks` (or pass the accurate kind) so `reject_token` does not misclassify it.
3. **Remove dead `ietf/` code**: delete unused `TrackStatusCode` and its `Encode`/`Decode` impls in `rs/moq-net/src/ietf/track.rs`, and remove or simplify unused `Ranked::reset_at` in `rs/moq-net/src/ietf/publisher.rs` if nothing in `ietf/` needs `SendStream::reset_at`.

Public API: none. Wire: none (conforms to existing `moq-transport` client `GOAWAY`).
