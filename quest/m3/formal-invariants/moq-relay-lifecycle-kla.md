# [M] Prove moq-relay auth-revocation propagation and drain termination with kla::live

## Goal

`kla::live` checks in `cargo nextest` prove two core lifecycle invariants in `rs/moq-relay` (`auth.rs`, `session.rs`, `shutdown.rs`, `cluster/`): (1) narrowing or revoking a session's grants withdraws affected announcements, routes, and active subscriptions without leaving stale access open, and (2) graceful shutdown drain terminates cleanly without stranding live sessions or dialed cluster links.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `rs/moq-relay` lifecycle `kla::live` checks out of monolithic `relay-and-auth.md` with named properties.

Scope:
- Drive pure `kla::live` machines over `moq-relay`'s auth-refresh/revocation state transitions and `shutdown::Observer` / `Serving` / `drain_link` lifecycle transitions proving:
  1. Grant narrowing/revocation always propagates to remove disallowed announcements, routes, and subscriptions.
  2. Shutdown drain (including pending admissions and dialed cluster links) reaches `Tally::default()` without deadlock or stranded sessions.
- Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Related

- [Two-phase relay shutdown](/quest/m3/embedder-slots/drain-exempt.md) - extends shutdown drain with an internal/final phase
- [Relay handoff routes](/quest/m4/relay-handoff-routes.md) - cluster handoff routing behavior
