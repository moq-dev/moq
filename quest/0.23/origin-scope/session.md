# [L] Unify Session and moq-relay live auth onto dynamic origin::Scope

## Goal

Remove `auth::Handle::authorize(&Grant)` and duplicated session-side limit enforcement (`scoped`/`limit`/`within_limit`) from `moq-net`'s and `js/net`'s `lite` and `ietf` protocol drivers (per `AGENTS.md` Cross-Package Sync), driving live session and non-session (`moq-relay` `/fetch`, WebRTC, embedders) peer limits through dynamically-scoped `origin::Producer` and `origin::Consumer` (`Origin.Producer` and `Origin.Consumer` in `js/net`) handles instead. Closes [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557).

Non-goals: removing wire token exchange (`auth::Handle::add` / `Credential`, peer's `granted` tally, `Handshake::requests` / `Issued` wire `AUTH` replies, or `moq-transport` per-request route tokens on `PUBLISH`/`PUBLISH_NAMESPACE`), wire protocol changes, or `moq-ffi` bindings.

## Plan

Settled decisions (2026-12-19, maintainer, `/quest-plan` on [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557)):

- ✅ Remove `auth::Handle::authorize(&Grant)` and `#[cfg(feature = "_relay")] Session::scope()` in `0.23` (`phase = "breaking"`) so callers drive the session's dynamic `origin::Scope` directly rather than duplicating authorization or state snapshots on `Session` (`moq-relay`'s `session/activity.rs` reads live prefixes directly from the `origin::Scope` controllers owned by `auth::Lease` / `Admitted::serve`) (rejected: keeping `Handle::authorize` as a wrapper, keeping `Session::scope()` as a read-only snapshot).
- ✅ Caller owns the full effective session scope via `origin::Scope` (unioning connection grant + accepted in-band `Issued` tokens), allowing deletion of `scoped`, `limit`, and `within_limit` from `auth::Link` and `auth::Gate` while keeping `Issued` for wire `AUTH` stream replies (`AUTH_OK`/`AUTH_GRANT`/`AUTH_ERROR`/revocation) (rejected: keeping a session-internal `Issued` grant overlay on top of `origin::Scope`).
- ✅ Unify `moq-relay` onto dynamic `origin::Scope` for both MoQ sessions (eliminating `Prefixes::all()` in `Cluster::scope_session`) and non-session readers (HTTP `/fetch`, WebRTC egress).

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/rust2-wasm/`, keep `js/net` hand-written until a measured `rattle2` replacement exists, and restore `js/net` cross-package parity here (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports).

Implementation guidance:

1. **Remove session-side limit enforcement from `moq-net` (`rs/moq-net/src/auth.rs`, `session.rs`, `lite/`, `ietf/`)**:
   - Delete `auth::Handle::authorize(&Grant)`, `#[cfg(feature = "_relay")] Session::scope()`, `Attached::scoped`/`issued`/`limited`, `Link::within_limit`, `Link::poll_limit`, and the limit half of `auth::Gate` / `Permit`.
   - Keep in `auth`: `Handle::add` / `Credential` and the peer's `granted` tally (what the peer lets *us* publish/subscribe), `Handshake::requests` / `Request` / `Issued` (driving wire `AUTH` stream replies and `moq-transport` token answers), and `moq-transport` per-request route tokens (`PUBLISH` / `PUBLISH_NAMESPACE`, which bind a single route rather than the session).
   - Update `DefaultGrant` (`rs/moq-net/src/auth.rs`) to watch the session's `origin::Producer` and `origin::Consumer` live scopes directly so default-acceptor sessions automatically send updated `AUTH_OK` / `AUTH_GRANT` frames whenever the caller changes the origin's `Scope`.
   - Simplify `lite::Publisher`, `lite::Subscriber`, `ietf::Publisher`, and `ietf::Subscriber`:
     - Egress (`Publisher`): stop polling `auth::Gate` for our limit on the peer; reading/announcing through the session's dynamically-scoped `origin::Consumer` automatically retracts announcements and terminates in-flight broadcasts, tracks, groups, fetches, and datagrams with `StreamError::Unauthorized`. Retain only peer-`granted` filtering (for `lite-07` what the peer lets us publish) and `moq-transport` request-token verification.
     - `moq-transport` request-carried session tokens (`SUBSCRIBE`/`FETCH`/`TRACK_STATUS`/`SUBSCRIBE_NAMESPACE` carrying an `AUTHORIZATION TOKEN`): if the session's `origin::Consumer` does not yet permit the path, enqueue the `auth::Request` on `Handshake::requests` and wait for the app's reply; document and enforce the invariant that the app updates its `origin::Scope` *before* calling `request.accept(grant)` so the woken request immediately sees the widened origin scope (or fails with the refusal / `Unauthorized`).
     - Ingress (`Subscriber`): rely on the session's dynamically-scoped `origin::Producer` for route withholding/re-attaching and in-flight track aborts on narrowing/widening; remove redundant `Held::Withheld` limit tracking in `lite::Subscriber` / `ietf::Subscriber` (retaining only peer-`granted` and `moq-transport` route-token checks).
   - Clean up `with_unlisted` / `Requester` / `Admission` in `rs/moq-net/src/model/origin.rs`: check the consumer's own live `OriginScope` instead of threading `auth::Link` / `auth::Gate` into `model/origin.rs`.

2. **Migrate `moq-relay` (`rs/moq-relay/src/cluster.rs`, `src/auth/refresh.rs`, `src/session/activity.rs`, `src/connection.rs`, `src/web.rs`)**:
   - In `Cluster::scope_session`, keep the mounted/excluded parent origin's static prefix scope unrestricted (root, mounts, and exclusions only, matching today's `Prefixes::all()` parent so nested monotonic scoping never caps widening) and replace the static `token.*.path` prefix argument at `origin.scope(&token.root, &scope)` with dynamic `origin::Scope` controllers initialized to the initial lease grant. Always construct both role-permitted handles (`publisher` and `subscriber`), even when an initial grant has empty prefixes in one direction (dynamic `Scope::new(Prefixes::new())` succeeds), so later in-band `AUTH` tokens or lease re-checks can widen either direction up to the parent's root/mounts/exclusions.
   - In `auth::refresh` (`rs/moq-relay/src/auth/refresh.rs`), replace `self.handle.authorize(&union)` with updating the session's publish and subscribe `origin::Scope` controllers to the union of all live credentials (initial connection lease + accepted in-band `Issued` tokens), updating the `origin::Scope` before calling `request.accept(...)` on in-band requests and dropping/revoking the scopes when the lease ends. Keep the `origin::Scope` controllers owned internally by `auth::Lease` / `Admitted::serve` and read their live prefixes in `rs/moq-relay/src/session/activity.rs` instead of `session.scope()`.
   - Wire non-session relay readers (HTTP `/fetch`, WebRTC egress) onto the same dynamic `origin::Scope` lease so revalidation/revocation cuts off active reads identically to MoQ sessions.

3. **JavaScript mirror (`js/net/src/auth_session.ts`, `auth_gate.ts`, `lite/`, `ietf/`, `js/net/api/index.api.md`)**:
   - Mirror the removal of session-side limit enforcement (`Handle.authorize` / duplicated `AuthSession` limit checks and `auth_gate.ts` limit half) in `js/net`, driving live session limits through dynamically-scoped `Origin.Producer` and `Origin.Consumer` handles while retaining peer-`granted` tally, `Handshake` requests / `Issued` wire `AUTH` replies, and `moq-transport` per-request route tokens.
   - Update `js/net/api/index.api.md` and `js/net/src/auth_session.test.ts` / `auth_gate.test.ts` / `session-limits.test.ts`.

4. **Docs, migration notes, and verification**:
   - Document `Handle::authorize` removal and `origin::Scope` / `Origin.Scope` migration in `MIGRATE.md` and PR `## Impact`.
   - Update `moq-net` auth tests, `js/net` auth tests, and `moq-relay` integration tests (`auth_lifetime`, `session_revalidate`, `tenant_matrix`, `public_rules`, `http_auth`), adding tests for: default-acceptor `DefaultGrant` updates on `origin::Scope::set`, `moq-transport` request-carried session token widening via `origin::Scope`, non-session HTTP `/fetch` revocation, and `Unlisted` per-selection revocation via a dedicated `origin::Scope`.
   - Run `just check` and `just test interop --all` (wire/session auth paths changed).

Public API: breaking in `moq-net` and `@moq/net` (`auth::Handle::authorize` and `#[cfg(feature = "_relay")] Session::scope` removed in Rust, mirrored in `js/net`; callers drive the `origin::Scope` / `Origin.Scope` controllers they pass to `Server`/`Client`). Wire: none.

## Required

- [Dynamic revocable origin::Scope in moq-net model](/quest/0.23/origin-scope/model.md) - provides `origin::Scope` and cascading model revocation

## Closes

- [#12557](https://github.com/moq-dev/moq/issues/12557)

## Related

- [Rename AUTH_OK to AUTH_GRANT and allow unsolicited connection grants in moq-lite-08-wip](/quest/0.23/lite-answer-before-auth-verdict.md) - touches `DefaultGrant` / `AUTH` stream setup in `0.23`
- [A regrant re-checks only the routes it can change](/quest/0.24/regrant-route-recheck.md) - check whether legacy lite-06 regrant work simplifies or retires after this cleanup
- [Require an origin to create broadcasts](/quest/0.23/origin-scope/broadcast-origin.md) - companion `0.23` cleanup making `origin` the sole broadcast owner
