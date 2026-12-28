# [M] Report opaque grant-supplied publisher IDs per live broadcast path

## Goal

Auth deciders can supply an optional bounded opaque `Grant.publisher` string (independent of `Grant.label` and updated in place on `revalidate` like `label`) across Rust (`moq-auth`, `moq-net`, `moq-relay`, `moq-stats`) and JS (`@moq/auth`, `@moq/stats`), and `moq-stats` reports the refcounted active publisher IDs per live broadcast path (`Usage.publishers`, omitted when empty and capped per path) without exposing them on media announcements. Existing grants and stats readers stay compatible.

Non-goals: adding publisher IDs to MoQ media announcements or wire routes, relying on `Grant.label` to disambiguate publishers, or breaking older stats consumers that omit `publishers`.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11963](https://github.com/moq-dev/moq/issues/11963)): ✅ `Grant.publisher` (bounded opaque string, updated in place on `revalidate` like `label`) + refcounted `Usage.publishers` (omitted when empty, capped per path) across Rust and JS (rejected: separate `Bucket.publishers` map; relying on `Grant.label`).

Decided 2026-12-14 (maintainer, [PR #11970](https://github.com/moq-dev/moq/pull/11970#issuecomment-7720528833)): ✅ Move to 0.23 and keep Usage.publishers (rejected: keeping in 0.22.x using Bucket.publishers). Published `moq-stats` `0.22.0` derives `Copy` on `pub struct Usage` (`rs/moq-stats/src/lib.rs`), so adding `Usage.publishers` removes `Copy` and is a breaking Rust API change that runs in `0.23` (`phase = "breaking"`).

Guidance:

1. **Auth grant (`rs/moq-auth/src/grant.rs`, `rs/moq-auth/src/wire.rs`, `js/auth/src/contract.ts`, `js/auth/src/wire.ts`)**:
   - Add optional `publisher: Option<String>` to `moq_auth::Grant` (already `#[non_exhaustive]` and non-`Copy`) and `GrantSchema` in `@moq/auth` (`z.optional(...)`).
   - Validate at the boundary: reject empty strings (or treat absent/empty consistently) and enforce a tight byte/character length cap so a misbehaving auth response cannot bloat stats frames.
   - Ensure `Grant` serialization omits `publisher` when `None`. Because `moq-auth` rejects unknown grant fields (`deny_unknown_fields` in `rs/moq-auth/src/wire.rs`, `z.strictObject` in `js/auth/src/contract.ts:254`), older relays refuse any grant carrying `publisher`: document rollout order clearly so auth servers only emit `publisher` once relays support it (checking `Request::relay` or upgrading all relays first).
2. **Relay grant propagation and revalidation (`rs/moq-relay/src/auth.rs`, `rs/moq-relay/src/cluster.rs`)**:
   - Carry `publisher` alongside `label` and `tier` on the admitted token/session and update it in place on `revalidate` (just as `fresh.tier != self.token.tier || fresh.label != self.token.label` does in `rs/moq-relay/src/auth.rs`), never closing the session when `publisher` changes.
   - Pass `publisher` into `moq_net::stats::SessionInfo` (additive builder method, e.g. `with_publisher`) and keep it strictly out of MoQ announcements/routes.
3. **Refcounted per-path ingress accounting (`rs/moq-net/src/stats.rs`)**:
   - Track active ingress publisher IDs per live path with a per-ID refcount (inside the path's `held` announce state or a sibling bounded map in `rs/moq-net/src/stats.rs`):
     - Opening an ingress announce increments the refcount for the session's current `publisher` ID; dropping the announce decrements it and removes the ID at zero (so two sessions sharing one ID keep it visible when one closes).
     - Updating a session's `publisher` on `revalidate` transfers the refcount for that session's live ingress announces cleanly from the old ID to the new ID.
     - Enforce a per-path cap on distinct active publisher IDs so hostile or high-cardinality publishers cannot cause unbounded stats growth.
4. **Stats wire format and consumers (`rs/moq-stats/src/lib.rs`, `produce.rs`, `aggregate.rs`, `js/stats/src/frame.ts`)**:
   - Expose sorted/deduplicated `publishers` on `moq_stats::Usage` (removing `Copy` from `Usage` in `0.23`, and also dropping `Copy` on `#[non_exhaustive]` `moq_stats::Totals` and `moq_stats::Announced` at the same time, decided 2026-12-28, so future non-`Copy` additions on stats structs stay semver-additive), omitted via `skip_serializing_if` when empty and defaulting to empty on decode so older nodes and readers stay compatible.
   - Mirror the schema and types in `js/stats/src/frame.ts` (using `z.optional(...)` so older stats frames omitting `publishers` stay wire-compatible) and merge per-node publisher sets (union, capped) in `moq-stats::aggregate`.
5. **Tests**:
   - Integration test matching [#11963](https://github.com/moq-dev/moq/issues/11963): two sessions with the same `label` and distinct `publisher` IDs both announce an unwatched path `p1`, only one announces `p2`, then one withdraws `p1`; verify each bucket reports the exact remaining IDs per path.
   - Two sessions sharing the same `publisher` ID on one path: closing one leaves the ID reported until the second closes.
   - Revalidate changing `Grant.publisher` updates active paths in place without reconnecting.
   - Multi-node `moq-stats::aggregate` union test and Rust/JS auth + stats codec round-trip tests; verify media announcements never contain `publisher`.

Public API: additive `Grant.publisher` in `moq-auth` / `@moq/auth` and `SessionInfo` builder in `moq-net`; `Usage.publishers` and dropping `Copy` on `#[non_exhaustive]` `moq_stats::{Usage, Totals, Announced}` (breaking change targeted for `0.23`, `phase = "breaking"`). Wire: additive optional JSON field on stats frames and auth `Grant` (strict grant decoding requires upgrading relays before auth servers emit `Grant.publisher`).

## Closes

- [#11963](https://github.com/moq-dev/moq/issues/11963)
