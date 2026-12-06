# [L] Decouple single-session moq-net from mesh routing and support unannounced SUBSCRIBE

## Goal

A single `moq-net::Session` (and `@moq/net` / `moq-ffi` equivalent) operates cleanly as a point-to-point MoQ connection without requiring a multi-route `Origin` or `kixel-net::route::Node`, and can directly send `SUBSCRIBE`, `FETCH`, and `TRACKS` for a broadcast path without prior `PUBLISH_NAMESPACE` or `SUBSCRIBE_NAMESPACE` (interoperating with stock `moq-transport` servers such as MediaMTX). Multi-route `Origin` / `Front` / `resume` failover layers cleanly on top of a route source interface supplied by `kixel-net` instead of coupling every `Session` to mesh routing.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`): ✅ make single-session point-to-point MoQ first-class in `moq-net`, `@moq/net`, and `moq-ffi` (fixing direct unannounced `SUBSCRIBE` against stock `moq-transport`), while keeping `moq-ffi` focused on MoQ and deferring `kixel-net` FFI bindings (rejected: keeping routing mandatory on every `Session`; exposing `kixel-net` routing and unicast APIs in `moq-ffi` in `0.23`).

This quest changes public API only (no wire changes), so it can land during `phase = "api"` after `extract.md`.

Steps:
- Separate single-session MoQ serving/consuming (`Session` directly consuming/publishing broadcasts over one connection) from multi-route `Origin` / `Front` / `resume` selection in `rs/moq-net/src/model/origin.rs`, `rs/moq-net/src/session.rs`, `rs/moq-net/src/client.rs`, and `rs/moq-net/src/server.rs`.
- Allow a single-session consumer to issue `SUBSCRIBE` / `FETCH` / `TRACKS` directly for a named broadcast path even when the peer sent no `PUBLISH_NAMESPACE` and refuses `SUBSCRIBE_NAMESPACE`, while preserving route-based resolution when attached to a multi-route `Origin` / `kixel-net` router.
- Mirror the single-session API in `js/net` (`@moq/net`) and update `rs/moq-ffi` plus all language wrappers (`py/`, `swift/`, `kt/`, `go/`, `dart/`, `cpp/moq/`) per Cross-Package Sync without adding `kixel-net` FFI bindings.
- Update `moq-cli` and `doc/` (removing the `0.22` announcements-required limitation on the Standards page once single-session unannounced `SUBSCRIBE` works).
- Add integration tests verifying direct unannounced `SUBSCRIBE` and `FETCH` against a `moq-transport` server that refuses `SUBSCRIBE_NAMESPACE`, and run `just check` plus `just test interop --all`.

Public API: breaking `moq-net`, `@moq/net`, and `moq-ffi` session/origin API changes for `0.23` (`!`). Wire: none.

## Required

- [Extract kixel-net foundation](/quest/m3/kixel-net/extract.md) - supplies `kixel-net` route and transport primitives below `moq-net`

## Related

- [Document announcements requirement](/quest/m3/ietf-require-announcements-doc.md) - `0.22` Standards page note superseded by this quest in `0.23`
