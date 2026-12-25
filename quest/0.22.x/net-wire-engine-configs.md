# [M] Spike: Collapse rs/moq-net internal lite/ietf session constructors into config structs with required auth

## Goal

Implement as an internal boundary spike and evaluate after implementation whether replacing `rs/moq-net`'s 11-argument / 7-argument internal `ietf::Subscriber::new` / `ietf::Publisher::new` constructors (and parallel `lite` session plumbing) with typed config structs carrying a required `auth: crate::auth::Link` field (removing the internal `.with_auth(auth)` silent-bypass trap where `new(...)` defaults to permissive `auth::Link::new(false)`) cleanly simplifies the internal engine boundary ahead of [moq-wire-crate](/quest/0.23/moq-wire-crate.md) (which promotes these modules into separate `moq-wire-lite` and `moq-wire-ietf` crates).

Because this is a **boundary-shape spike**, open a draft PR, evaluate whether the real diff genuinely improves readability and eliminates the silent-auth-bypass footgun across `lite/`, `ietf/`, `client.rs`, `server.rs`, and tests, and pause for a maintainer keep/revise/drop verdict before merging. Purely internal and non-breaking (`0.22.x`).

Non-goals: changing any public API in `moq-net` (public `Client::with_auth` has no silent bypass), changing wire behavior, or splitting `moq-wire` early.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Scope all of this cleanup to a single non-breaking `0.22.x` internal refactor ahead of [moq-wire-crate](/quest/0.23/moq-wire-crate.md), since the `.with_auth` silent-bypass trap is purely on internal `ietf::Publisher::new` / `ietf::Subscriber::new` and public `Client::with_auth` has no bypass (rejected: splitting a `0.23` breaking quest; dropping it to let `moq-wire-crate` clean it up during the crate split).
- ✅ Evaluate the implemented shape in a draft PR before merging to verify it genuinely shrinks boilerplate and removes the auth-bypass footgun.

Steps:

1. **Introduce typed internal config structs in `rs/moq-net/src/ietf/` (and align `lite/`)**:
   - `rs/moq-net/src/ietf/publisher.rs`: replace the 7-arg `Publisher::new(...)` + optional `.with_auth(auth)` (which silently defaults to `auth::Link::new(false)`) with `Publisher::new(PublisherConfig { ..., auth })` where `auth: crate::auth::Link` is required (no `Default` bypass).
   - `rs/moq-net/src/ietf/subscriber.rs`: replace the 11-arg `Subscriber::new(...)` + optional `.with_auth(auth)` (which also spawns `poll_limit` only if `.with_auth` was remembered!) with `Subscriber::new(SubscriberConfig { ..., auth })`, deleting `#[expect(clippy::too_many_arguments)]`.
   - `rs/moq-net/src/ietf/session.rs`, `rs/moq-net/src/lite/session.rs`, `rs/moq-net/src/client.rs`, and `rs/moq-net/src/server.rs`: align `lite`/`ietf` start/session config structs (removing `#[expect(clippy::too_many_arguments)]` on `Server::start_lite` / `start_ietf` where a shared internal config struct simplifies both paths).
   - Update internal white-box tests (`ietf/publisher/tests.rs`, `ietf/publisher/serve_tests.rs`, `ietf/subscriber/tests.rs`, `ietf/subscriber/joining_fetch_tests.rs`) with a clean test helper that supplies `auth::Link` explicitly.
2. **Verify**: run `just check` on `moq-net` (and workspace consumers).
3. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta, before/after construction sites in `ietf/session.rs`, `client.rs`, `server.rs`, and test suites, and confirm zero `#[expect(clippy::too_many_arguments)]` or silent `auth::Link::new(false)` defaults remain on engine constructors.
   - Add a `Maintainer:` decision under PR `## Waiting` (keep & merge / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: none (internal `rs/moq-net` engine constructors only; spike evaluated before merging). Wire: none.

## Related

- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - promotes `lite/` and `ietf/` into separate crates in `0.23`
