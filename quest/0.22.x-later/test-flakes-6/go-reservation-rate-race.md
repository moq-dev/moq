# [XS] Fix Go TestReservationUpdateReleasesSubscribedTrack rate-unavailable race

## Goal

`go test -race ./...` (`TestReservationUpdateReleasesSubscribedTrack` in `go/wrapper/bandwidth_test.go`) passes reliably on macOS and Linux without failing with `rate unavailable, want 0`.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10886](https://github.com/moq-dev/moq/issues/10886) (auto-planned per the standing flake rule).

Root cause verified on `main`: `go/wrapper/bandwidth_test.go:20-71` dials with no active reservation, then calls `Reserve` and immediately invokes synchronous `sibling.Rate()` (line 71). In `rs/moq-tokio/src/connection.rs:555, 1790-1822`, `Shared::connected()` seeds `send_bw`, then `Connection::run` polls `Mirror::poll` with `wanted == false` and executes `out.set(None)`. When Go subsequently creates reservations (`wanted = true`) and immediately calls `sibling.Rate()`, the Tokio background task may not have woken yet to forward the live estimate (matching the documented contract at `connection.rs:1657-1658`).

Note: Go's `Reservation` only exposes `Rate`, `Update`, and `Cancel` (its rate-change consumer observes receive bandwidth, not the send estimate).

Fix:
- Reproduce the race in `go/wrapper/bandwidth_test.go` (and check whether `Mirror::poll` unnecessarily wipes a freshly seeded `out` on the initial `prev: None -> false` edge).
- Put event-driven send-rate assertions in the Rust FFI allocator fixture (which already has a test-only reservation consumer), and keep `TestReservationUpdateReleasesSubscribedTrack` focused on Go wrapper behavior without racing `Mirror::poll` (for example, holding an active reservation across dial or asserting on wrapper update/release semantics without assuming synchronous `Mirror::poll` catch-up after an idle dial).

Public API: none. Wire: none.

## Closes

- [#10886](https://github.com/moq-dev/moq/issues/10886)
