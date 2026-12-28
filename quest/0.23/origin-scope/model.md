# [L] Dynamic revocable origin::Scope in moq-net and @moq/net model

## Goal

Generalize `origin::Producer::scope` and `origin::Consumer::scope` in place (in both `rs/moq-net` and `js/net` per `AGENTS.md` Cross-Package Sync) to accept either static `Prefixes` (zero watch overhead) or a live, revocable `origin::Scope` / `Origin.Scope` controller whose narrowing, widening, explicit revocation, and drop/close semantics propagate across origin announcements/routes and cascade into every handed-out `broadcast::Consumer`, `track::Consumer`/`Subscriber`/fetch, `group::Consumer`, `datagram::Consumer`, and `meta::Consumer` (and symmetrically retract/re-attach published routes and abort in-flight published tracks on `origin::Producer`).

Non-goals: adding standalone `broadcast::Consumer::revocable()`, moving wire token negotiation into the model, refactoring `Session` / `moq-relay` / `AuthSession` auth (handled in [session](/quest/0.23/origin-scope/session.md)), or exposing `moq-ffi` bindings.

## Plan

Settled decisions (2026-12-19, maintainer, `/quest-plan` on [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557)):

- ✅ Defer to `0.23` (`phase = "breaking"`) and generalize `origin::Producer::scope` / `origin::Consumer::scope` in place as a single method rather than introducing an awkward additive duplicate in `0.22.x` (rejected: additive `with_scope` / `scope_with` in `0.22.x`, pair-returning `scoped(root, prefixes) -> (Handle, Scope)`).
- ✅ Expose a single cloneable `origin::Scope` controller (`Scope::new(prefixes)`, `Scope::all()`, `.set(prefixes)`, `.revoke(err)`) backed by a `kio::Producer` channel, and accept static `&Prefixes` / `Prefixes` (zero-overhead static variant) or `&origin::Scope` (minting an internal read-only `kio::Consumer` watch so the caller retains RAII ownership) via a sealed conversion trait into `scope(root, scope)` (rejected: split public `scope::Producer` / `scope::Consumer` types).
- ✅ Dropping the last clone of a dynamic `origin::Scope` controller revokes access with `Error::Stream(StreamError::Unauthorized)` (RAII, matching `Route`, `Credential`, and `broadcast::Producer`), whereas static `&Prefixes` has no controller and never closes (rejected: drop freezes current prefixes).
- ✅ Apply dynamic scoping symmetrically to both `origin::Consumer` and `origin::Producer` (rejected: `origin::Consumer` only).
- ✅ Defer `moq-ffi` until a binding caller needs it (rejected: upfront `moq-ffi` bindings).

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782), superseding the 2026-12-19 Rust-only carve-out): ✅ retire `quest/0.23/rust2-wasm/`, keep `js/net` hand-written until a measured `rattle2` replacement exists, and restore `js/net` cross-package parity here (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports).

Note 2026-12-28 (maintainer, `0.23` audit & roadmap plan + `moq-net` Rattle redesign): ✅ graduated `origin-view-and-listing-options-spike` into settled scope here so `origin::View`, listing options, `RouteMeta`, and dynamic `origin::Scope` land together in one coherent `origin` API pass across Rust and JS (rejected: spiking `origin::View` separately after `origin::Scope`), wired directly over `rattle/route_node`'s monotonic `ScopeView` after `moq-net-redesign` cuts `rs/moq-net` and `js/net` over so dynamic scoping is not built twice.

- **Declarative `origin::View`, listing options, and `RouteMeta` (folded from `origin-view-and-listing-options-spike`)**:
  - Collapse `scope_exact`, `exclude`, `exclude_hidden`, `mount`, and `mount_exact` onto a declarative `origin::View` builder (`producer.view(View)` / `consumer.view(View)`, accepting static `&Prefixes` or dynamic `&origin::Scope` cleanly, while keeping `scope(root, scope)` as the one-line shorthand).
  - Move `Consumer::covering` (and related listing options) off `origin::Consumer` onto the listing call options (`announced` / `routes` options), and name the previously anonymous route-metadata tuple as `RouteMeta`, mirrored across `js/net` (`Origin.View`, listing options, `RouteMeta`).

Implementation guidance:

1. **`origin::Scope` controller and `OriginScope` integration (`rs/moq-net/src/model/origin.rs`)**:
   - Add `origin::Scope` wrapping a `kio::Producer` of `(Prefixes, Option<Error>)` (or an enum `Live(Prefixes) | Revoked(Error)`).
   - Provide `Scope::new(prefixes: Prefixes)`, `Scope::all()`, `Scope::set(&self, prefixes: Prefixes)` (no-op once revoked), `Scope::revoke(&self, err: Error)` (terminal; first error wins), and `Scope::prefixes(&self)` / `is_revoked(&self)`. Dropping the last `Scope` closes the `kio::Producer`, which readers observe as `Error::Stream(StreamError::Unauthorized)`.
   - Generalize `origin::Producer::scope(&self, root, scope)` and `origin::Consumer::scope(&self, root, scope)` to accept `&Prefixes`, `Prefixes`, or `&origin::Scope`.
   - Static empty prefixes still fail with `StreamError::Unauthorized`; a dynamic `Scope::new(Prefixes::new())` succeeds (starting with no permitted paths so callers can widen it later with `.set(...)`, e.g. when in-band `AUTH` grants arrive).
   - Composing nested dynamic and static scopes (`scope`, `scope_exact`, `exclude`, `exclude_hidden`, `mount`, `mount_exact`) must remain strictly monotonic: every effective check intersects the parent chain and never escalates above an ancestor's prefixes, exclusions, or revocation.
   - Note that a `with_unlisted` handler needing per-selection revocation can obtain its `broadcast::Consumer` from a per-selection dynamically-scoped `origin::Consumer` and revoke/drop that `Scope`, covering single-reader revocation on a shared path without adding a separate `broadcast::Consumer::revocable()` API.

2. **Consumer-side cascading revocation (`broadcast`, `track`, `group`, `datagram`, `meta`)**:
   - Thread an optional lightweight revocation watch (`Option<...>`, `None` when no dynamic scope is in the chain so static readers pay only a `None` branch) from `origin::Consumer` through `broadcast::Consumer` → `track::Consumer` → `track::Subscriber` / `track::Fetching` / `track::Info` queries → `group::Consumer` → `datagram::Consumer` and `meta::Consumer`.
   - Store the resolved path alongside the watch (or watch the scope against the broadcast's rooted path, latching terminal once the path is dropped or the scope revokes so a later widen never resurrects a terminated handle).
   - Once revoked or narrowed out:
     - `origin::Routes` / `announce::Consumer` retracts announcements for removed paths (and `Following` observes offline/ended); widening via `Scope::set` re-announces withheld paths and admits new `request`/`lookup` calls.
     - `broadcast::Consumer::is_closed()` and `closed()` report closed; `track()`, `datagrams()`, `meta()`, and track listings fail with the scope's error (`StreamError::Unauthorized` on narrowing/drop, or the `revoke(err)` error).
     - Live `track::Subscriber`, `group::Consumer`, `datagram::Consumer`, `meta::Consumer`, and pending fetches fail their next poll with the error and release demand immediately (frames already popped/read stay readable).
     - Ensure the watch holds no strong reference that keeps a broadcast or track alive past its own end.

3. **Producer-side dynamic scoping (`rs/moq-net/src/model/origin.rs`)**:
   - `origin::Producer::route` / `claim` reject paths outside the current live scope with `StreamError::Unauthorized` (or the revoke error).
   - When a producer's dynamic `Scope` narrows: withhold/retract routes published through that handle whose paths are no longer covered and abort their in-flight served tracks/datagrams with `StreamError::Unauthorized` (keeping the `Route` handle withheld so widening via `Scope::set` re-attaches it if still live).
   - When `Scope::revoke(err)` fires or the last `Scope` drops: retract all routes and end the handle permanently.
   - Expose an internal `pub(crate)` watch helper on `origin::Producer` / `origin::Consumer` so `Session`'s `DefaultGrant` (in [session](/quest/0.23/origin-scope/session.md)) can observe effective allowed prefixes as they change.

4. **JavaScript mirror (`js/net/src/origin.ts`, `broadcast.ts`, `track.ts`, `group.ts`, `datagram.ts`, `meta.ts`, `js/net/api/index.api.md`)**:
   - Mirror `Origin.Scope` (`new Origin.Scope(prefixes)`, `Origin.Scope.all()`, `.set(prefixes)`, `.revoke(err)`, `.close()` for explicit disposal) and generalize `Origin.Producer.scope(root, scope)` and `Origin.Consumer.scope(root, scope)` to accept static `Path.Prefixes` or a dynamic `Origin.Scope`.
   - Cascade narrowing and revocation monotonically through `Origin.Consumer` announcements/routes, `Broadcast.Consumer`, `Track.Consumer`/`Subscriber`/`Ordered`/fetches, `Group.Consumer`, `Datagram.Consumer`, and `Meta.Consumer`, and symmetrically withhold/re-attach routes and abort in-flight published tracks on `Origin.Producer`.
   - Update `js/net/api/index.api.md` and add Bun unit tests in `js/net/src/origin.test.ts` covering static/dynamic scoping, monotonic composition, narrowing/widening/re-announce, explicit revocation, and demand release.

5. **Verification**:
   - Unit tests in `rs/moq-net/src/model/origin/tests.rs` and `js/net/src/origin.test.ts` covering: static `&Prefixes` zero-change behavior, dynamic narrow/widen/re-announce, explicit `revoke(err)`, RAII drop / explicit close revocation, two independently scoped `origin::Consumer`s on the same path where revoking one leaves the other untouched, `Unlisted` backed by a dynamically-scoped `origin::Consumer`, demand release on revocation, producer route withhold/re-attach/abort, and monotonic composition with nested `scope`/`scope_exact`/`mount`/`exclude`.
   - Add a second independent verification: a seeded/property state-machine test stepping random sequences of `set`, `revoke`, `drop`, `route`, `request`, `subscribe`, and `fetch` across nested scopes and asserting monotonic access, prompt demand release, and no resurrection of revoked handles.
   - Run a hot-path read benchmark comparing static (`None`) vs dynamic scope on `group::Consumer` / `track::Subscriber` to confirm `None` adds no measurable regression and dynamic is bounded to a cheap check.
   - Run `just check` across Rust and JS.

Public API: breaking in `moq-net` and `@moq/net` (`origin::Scope` / `Origin.Scope` added; `origin::Producer::scope` and `origin::Consumer::scope` generalized in place in both Rust and JS). Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - cuts `rs/moq-net` onto `rattle/route_node` (`ScopeView`) so dynamic scoping is wired once
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - cuts `js/net` onto the redesigned engine before exposing `Origin.Scope` / `Origin.View`

## Related

- [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557) - closed by [session](/quest/0.23/origin-scope/session.md) once model scoping and session/relay unification both land
- [moq-dev/moq#11250](https://github.com/moq-dev/moq/issues/11250) - compose `scope_exact` and `mount_exact` monotonically with dynamic `origin::Scope`
- [Unify Session and moq-relay live auth onto dynamic origin::Scope](/quest/0.23/origin-scope/session.md) - wires `Session` and `moq-relay` onto this primitive
- [Require an origin to create broadcasts](/quest/0.23/origin-scope/broadcast-origin.md) - companion `0.23` cleanup making `origin` the sole broadcast owner
