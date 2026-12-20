# Dynamic origin scoping and broadcast ownership

## Goal

Make `origin` the single authority and ownership boundary in `moq-net` for `0.23`:

- `origin::Producer::scope` and `origin::Consumer::scope` support dynamic, revocable scoping whose narrowing and revocation cascade into every handed-out `broadcast`, `track`, `group`, and `datagram` handle.
- `Session` and `moq-relay` enforce live peer limits through the session's dynamically-scoped origin handles instead of duplicated wire-driver `auth::Gate` checks and `auth::Handle::authorize(&Grant)`.
- Broadcasts always belong to an `origin` (created via `origin::Producer::route` or `origin::Producer::create_broadcast`), retiring standalone `broadcast::Info::produce()` and `broadcast::Producer::new()`.

Non-goals: moving wire token exchange (`AUTH` streams, retries, peer's `granted` tally, `moq-transport` per-request route tokens) into the model, adding standalone `broadcast::Consumer::revocable()`, updating hand-written `js/net` (retired in `0.23` by [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), or adding `moq-ffi` bindings before a binding caller needs them.

## Plan

This epic splits cleanly into model-level dynamic scoping, session/relay auth unification (blocked on model scoping), and standalone broadcast retirement (independent and parallelizable with model scoping). All three target `0.23` (`phase = "breaking"`).

## Related

- [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557) - revoking a reader's broadcast and everything read through it
- [Add local exact-path mount_exact and scope_exact on moq-net Origin](/quest/0.22.x/origin-exact-scope-mount.md) - exact-path scoping that dynamic `origin::Scope` must compose with monotonically
- [Rename AUTH_OK to AUTH_GRANT and allow unsolicited connection grants in moq-lite-08-wip](/quest/0.23/lite-answer-before-auth-verdict.md) - related `0.23` auth stream wire work
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - replaces hand-written `js/net` in `0.23`
- [A regrant re-checks only the routes it can change](/quest/m4/regrant-route-recheck.md) - legacy lite-06 regrant path affected by session auth cleanup
