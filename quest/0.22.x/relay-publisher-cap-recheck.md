# [M] Re-check auth grants on 0 <-> 1 active publications with Request.publishing

## Goal

Let both embedded and HTTP auth servers enforce per-tenant concurrent publisher caps accurately on bidirectional (`role: None`) MoQ sessions by adding an optional `publishing: Option<bool>` field to `moq_auth::Request` (mirrored in `@moq/auth`) and having `moq-relay` re-check the session's grant when a session transitions between `0 -> 1` and `1 -> 0` active publications.

Non-goals: adding a synchronous in-process admission callback like `Cluster::on_unlisted`, polling session activity from outside `moq-relay`, or changing `Role::Subscriber` sessions (which already receive no publisher handle).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14054](https://github.com/moq-dev/moq/issues/14054)): ✅ re-check the grant when a session transitions from `0 -> 1` and `1 -> 0` active publications, carrying an additive `publishing` field on auth `Request` (`moq-auth`, `@moq/auth`, `moq-relay`), fitting `AGENTS.md`'s session auth verdict rule and working for HTTP auth servers too (rejected: synchronous in-process gate like `Cluster::on_unlisted`).

Verified state on `main`:
- `rs/moq-auth/src/request.rs:19-95`: `moq_auth::Request` (`#[non_exhaustive]`, `#[serde_with::skip_serializing_none]`) carries lifecycle events (`Connect`, `Attach`, `Revalidate`, `End`) and session metadata, with no field indicating whether the session currently has active publications.
- `js/auth/src/contract.ts:182-284`: `BaseRequestSchema` / `RequestSchema` mirror `moq_auth::Request` for TypeScript auth servers and must be updated in the same PR per `AGENTS.md` Cross-Package Sync.
- `rs/moq-relay/src/cluster/admit.rs:132-137`: `scope_session` gives every non-`Role::Subscriber` session (including bidirectional `role: None` viewers on public-publish namespaces) a publisher handle; `rs/moq-relay/src/session/activity.rs:107-112` already exposes per-connection active publications in snapshots, but auth revalidation is only driven by grant cadence or `POST /sessions/revalidate` (`rs/moq-relay/src/session.rs:233`).

Implementation guidance:
- **`moq-auth` (`rs/moq-auth/src/request.rs`, `rs/moq-auth/src/client.rs`, `rs/moq-auth/src/lease.rs`)**:
  - Add additive `pub publishing: Option<bool>` to `moq_auth::Request` (defaulting to `None` in `Request::new`, omitted on the wire when `None` for older relays/servers, `Some(true)` once the session has active publications and `Some(false)` when it drops back to zero).
  - Ensure `moq_auth::client` / `lease` can carry the latest `publishing` state on the triggered `Event::Revalidate` (and on `Event::End` so the auth server releases any publisher slot cleanly even if the session closes while publishing), coalescing rapid `0 -> 1 -> 0` flips so at most one revalidation is in flight per session and a stale verdict never races a newer transition.
- **`@moq/auth` (`js/auth/src/contract.ts`)**:
  - Add optional `publishing: z.optional(z.boolean())` to `BaseRequestSchema` (regenerating `js/auth/api/index.api.md` via `just js fix`) and add contract round-trip tests matching Rust.
- **`moq-relay` (`rs/moq-relay/src/cluster/admit.rs`, `rs/moq-relay/src/session.rs`, `rs/moq-relay/src/session/activity.rs`)**:
  - Track active publication count transitions (`0 -> 1` and `1 -> 0`) per admitted client session (excluding cluster peer/upstream links unless appropriate; keep behavior explicit and bounded).
  - Trigger a grant re-check on `0 -> 1` and `1 -> 0` transitions with the updated `publishing` flag so an auth server (embedded or HTTP) can accept or refuse/narrow the grant (for example, denying publish rights or refusing the session when a tenant's concurrent publisher cap is reached) and release the tenant's publisher slot when the last publication ends or the session closes.
  - Bound transition-triggered re-checks so a hostile client flapping announces (`0 -> 1 -> 0 -> 1 ...`) cannot amplify auth-server load unboundedly (coalesce in-flight re-checks and document the bound).
- **Tests & docs**:
  - Add Rust unit/integration tests covering bidirectional watch-only sessions (`publishing` never flips to `true`), `0 -> 1` transition triggering a re-check with `publishing: Some(true)` (both admitted and refused/narrowed), `1 -> 0` releasing with `publishing: Some(false)`, session close while publishing, and hostile rapid-flap coalescing.
  - Update auth contract docs (`doc/bin/relay/auth.md` if present) and run `just api-diff --deny --changed=origin/main` + `just js check`.

Public API: additive (`moq_auth::Request.publishing`, `@moq/auth` `Request.publishing`). Wire: additive optional JSON field on the relay-to-auth HTTP contract.

## Closes

- [#14054](https://github.com/moq-dev/moq/issues/14054)
