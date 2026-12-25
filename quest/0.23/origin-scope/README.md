# Dynamic origin scoping and broadcast ownership

## Goal

Make `origin` the single authority and ownership boundary in `moq-net` and `@moq/net` (`js/net`) for `0.23`:

- `origin::Producer::scope` and `origin::Consumer::scope` (and `Origin.Producer.scope` / `Origin.Consumer.scope` in `js/net`) support dynamic, revocable scoping whose narrowing and revocation cascade into every handed-out `broadcast`, `track`, `group`, and `datagram` handle.
- `Session` and `moq-relay` (and `js/net`'s `AuthSession`) enforce live peer limits through the session's dynamically-scoped origin handles instead of duplicated wire-driver `auth::Gate` checks and `auth::Handle::authorize(&Grant)`.
- Broadcasts always belong to an `origin` (created via `origin::Producer::route` or `origin::Producer::create_broadcast`, mirrored on `js/net` `Origin.Producer`), retiring standalone `broadcast::Info::produce()` / `broadcast::Producer::new()` (and `new Broadcast.Producer()` in `js/net`).

Non-goals: moving wire token exchange (`AUTH` streams, retries, peer's `granted` tally, `moq-transport` per-request route tokens) into the model, adding standalone `broadcast::Consumer::revocable()`, or adding `moq-ffi` bindings before a binding caller needs them.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/rust2-wasm/`, commit only to graduating `auth` to `rattle2` ([moq-dev/moq#13783](https://github.com/moq-dev/moq/issues/13783)), keep `js/net` hand-written until a measured `rattle2` replacement exists, and restore `js/net` cross-package parity across this epic (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports).

This epic splits cleanly into model-level dynamic scoping, session/relay auth unification (blocked on model scoping), and standalone broadcast retirement (independent and parallelizable with model scoping). All three target `0.23` (`phase = "breaking"`) across both `rs/moq-net` and `js/net` per `AGENTS.md` Cross-Package Sync.

## Related

- [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557) - revoking a reader's broadcast and everything read through it
- [moq-dev/moq#11250](https://github.com/moq-dev/moq/issues/11250) - exact-path scoping (`scope_exact` / `mount_exact`) that dynamic `origin::Scope` must compose with monotonically
- [Rename AUTH_OK to AUTH_GRANT and allow unsolicited connection grants in moq-lite-08-wip](/quest/0.23/lite-answer-before-auth-verdict.md) - related `0.23` auth stream wire work
- [A regrant re-checks only the routes it can change](/quest/0.24/regrant-route-recheck.md) - legacy lite-06 regrant path affected by session auth cleanup
