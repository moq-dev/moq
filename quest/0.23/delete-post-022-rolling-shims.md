# [S] Delete post-0.22 rolling-upgrade shims across kuic, moq-auth, and @moq/auth

## Goal

Remove the two temporary `kuic` and `moq-auth`/`@moq/auth` rolling-upgrade compatibility shims that shipped to bridge pre-`0.22.4` rollouts and are explicitly marked for deletion at the next version cut, across both Rust and JS (`@moq/auth`) without breaking `0.22.4+ <-> 0.23` rolling upgrades:

1. `kuic`'s legacy 3+5 `FxHasher` CID layout fallback (requiring `0.22.4+` / `kuic 0.1.4+` before upgrading to `0.23`).
2. `moq-auth` / `@moq/auth`'s pre-`0.22` query-JWT attachment rewrite AND stop writing `peer: true` beside `link` (keeping the `peer` read alias one cycle longer for `0.22` auth servers, matching `/quest/0.23/grant-alias-delete.md`).

Note 2026-12-28 (`moq-net` Rattle redesign): the three former `moq-net`/`@moq/net` shims (relative `?path=room` Unix setup target, capped-recovery `Stall` grace timer, and `lite-06 -> lite-07` relay transit `Dominators` index) are folded directly into [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md) (`wire-lite08.md`, `wire-lite07-compat.md`, `cutover-rs.md`, `cutover-js.md`) so this quest runs immediately in parallel with zero legacy `moq-net` churn.

Non-goals: deleting the `peer` *read* alias before `0.24` (doing so in `0.23` would break `0.22` auth servers talking to `0.23` relays); removing `#[deprecated]` APIs or escaped-slash / boundary-overlap shims already tracked in `/quest/0.23/remove-deprecated-apis.md`; removing the `foo/**` grant alias already tracked in `/quest/0.23/grant-alias-delete.md`; touching `rs/moq-net` or `js/net`.

## Plan

Both shims exist solely for rolling upgrades from pre-`0.22.4` releases. `0.22.0+` relays already send attached credentials as tokens (`da1c9c96ef5`), and `0.22.4+` (`kuic 0.1.4+`) issues SipHash CIDs. Upgrading directly to `0.23` therefore requires stepping through `0.22.4+` first (documented under `## Impact` for `MIGRATE.md`, matching `remove-deprecated-apis.md`'s boundary-overlap shim).

1. **`kuic` legacy 3+5 `FxHasher` CID layout** (`rs/kuic/src/cid_generator.rs:221-255,290-296,322-338,354-358`, `rs/kuic/src/config/endpoint.rs:185-197`, `rs/kuic/README.md`):
   - Remove `legacy_key` from `HashedConnectionIdGenerator`, `legacy_signature`, `LEGACY_NONCE_LEN`, `LEGACY_SIGNATURE_LEN`, the fallback branch in `validate`, and the rollout shim note in `rs/kuic/README.md`; update `validate_legacy_keyed_cid_during_rollout` to assert legacy 3+5 CIDs are rejected.
   - Remove `legacy_cid_key` HKDF expansion in `EndpointConfig::build` (including its `#12548` shim comment) and simplify `HashedConnectionIdGenerator::from_reset_keys` to take only `sip_key: [u8; 16]`.
   - `kuic` sits in `version.json` `groups.rust.kuic`; deleting this internal rollout fallback requires no public API change on `kuic`, and bundling it here avoids a standalone `[XS]` PR (its earlier standalone quest was pruned as too small). Relays running `0.22.0..0.22.3` (`kuic 0.1.0..0.1.3`) must step through `0.22.4+` before `0.23` so stateless resets keep validating existing connections during rollout.
2. **`moq-auth` and `@moq/auth` query-JWT attachment rewrite + step 1 of `peer` removal** (Cross-Package Sync across Rust and JS):
   - `rs/moq-auth/src/serve.rs:533-541`: delete the `(Some(_), None) => query_jwt(request)` rewrite branch so an attached credential without an in-band token fails directly with `Denial::MalformedToken` (`0.22.0+` relays already send attached credentials in `request.token`).
   - **Two-step `peer` removal (matching `/quest/0.23/grant-alias-delete.md`)**: `0.22`'s `moq-auth` and `@moq/auth` write `peer: true` beside every `link`, and both readers reject unknown fields (`deny_unknown_fields` at `rs/moq-auth/src/wire.rs:361`, `z.strictObject` at `js/auth/src/contract.ts:291`), so deleting the *read* in `0.23` would break `0.22 auth server -> 0.23 relay` cluster links.
     - In `0.23` (this quest): stop *writing* `peer: true` in `rs/moq-auth/src/wire.rs:415` (`peer: None`) and `js/auth/src/contract.ts:433` (drop `peer: true` synthesis in `spelled`), update `test/mesh-replay/replay.py:682` to emit `{"link": "peer"}` without `"peer": True`, and update `js/auth/api/*.api.md` and tests.
     - Keep *reading* `peer: Option<bool>` in `rs/moq-auth/src/wire.rs:425-430` and `js/auth/src/contract.ts:368,406,432` during `0.23` so `0.23` relays still accept grants from `0.22` auth servers. Update their comments and add a `quest/0.24/` follow-up in the implementing PR to delete the `peer` read in `0.24`.

Verify:

- `just check` and `moq-auth` / `@moq/auth` contract tests and `kuic` CID tests pass.
- Mark the PR title with `!` and document under `## Impact` for `MIGRATE.md`: upgrading to `0.23` requires stepping through `0.22.4+` first (for SipHash CIDs), and `moq-auth`/`@moq/auth` stop emitting `peer: true` (requiring `0.22+` relays that read `link`).

Public API: breaking wire/contract change in `moq-auth` and `@moq/auth` (stops emitting legacy `peer: true`; keeps reading `peer` until `0.24`), internal rollout cleanup in `kuic`. Wire: none.

## Related

- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling `0.23` cleanup for `#[deprecated]`, escaped-slash, and boundary-overlap shims
- [Delete foo/** grant alias in 0.23](/quest/0.23/grant-alias-delete.md) - sibling two-step `0.23`/`0.24` grant migration in `moq-auth` and `@moq/auth`
- [Auth limit refusal shim cleanup](/quest/0.23/auth-limit-refusal-023.md) - sibling `0.23` auth refusal cleanup
