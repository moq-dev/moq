# [M] Delete post-0.22 rolling-upgrade shims across kuic, moq-auth, moq-net, and @moq/net

## Goal

Remove five temporary rolling-upgrade compatibility shims that shipped to bridge pre-`0.22.4` rollouts and are explicitly marked for deletion at the next version cut, across both Rust and JS (`@moq/auth`, `@moq/net`) without breaking `0.22.4+ <-> 0.23` rolling upgrades or any published MoQ wire version:

1. `kuic`'s legacy 3+5 `FxHasher` CID layout fallback (requiring `0.22.4+` / `kuic 0.1.4+` before upgrading to `0.23`).
2. `moq-auth` / `@moq/auth`'s pre-`0.22` query-JWT attachment rewrite AND stop writing `peer: true` beside `link` (keeping the `peer` read alias one cycle longer for `0.22` auth servers, matching `/quest/0.23/grant-alias-delete.md`).
3. `moq-net` / `@moq/net`'s relative `?path=room` Unix setup target compatibility exception (requiring `0.22.4+` Unix clients before upgrading relays to `0.23`).
4. `moq-net` / `@moq/net`'s capped recovery `Stall` grace timer workaround for pre-`0.22` relays.
5. `moq-net`'s `lite-06 -> lite-07` relay transit `Dominators` index and transit priority demotion.

Non-goals: removing the `lite-07` `Min Age` of `0` shim in `rs/moq-net/src/lite/publisher/subscribe.rs:867-873` (explicitly scheduled for the bump *after* `0.23`); deleting the `peer` *read* alias before `0.24` (doing so in `0.23` would break `0.22` auth servers talking to `0.23` relays); removing `#[deprecated]` APIs or escaped-slash / boundary-overlap shims already tracked in `/quest/0.23/remove-deprecated-apis.md`; removing the `foo/**` grant alias already tracked in `/quest/0.23/grant-alias-delete.md`; dropping or refusing published `moq-lite-01..06` wire versions.

## Plan

All five shims exist solely for rolling upgrades from pre-`0.22.4` releases. `0.22.0+` relays already send attached credentials as tokens (`da1c9c96ef5`), interpret omitted max delay on capped recoveries correctly, and negotiate `moq-lite-07` for relay peering; `0.22.4+` (`kuic 0.1.4+`, `moq-net 0.22.4+`) also issues SipHash CIDs and sends absolute Unix setup targets. Upgrading directly to `0.23` therefore requires stepping through `0.22.4+` first (documented under `## Impact` for `MIGRATE.md`, matching `remove-deprecated-apis.md`'s boundary-overlap shim). Keeping these shims forces every change to `kuic` CID validation, `moq-auth`/`@moq/auth` grant serialization, and `moq-net`/`@moq/net`'s route table and recovery state machine to preserve dead rollout paths.

1. **`kuic` legacy 3+5 `FxHasher` CID layout** (`rs/kuic/src/cid_generator.rs:221-255,290-296,322-338,354-358`, `rs/kuic/src/config/endpoint.rs:185-197`, `rs/kuic/README.md`):
   - Remove `legacy_key` from `HashedConnectionIdGenerator`, `legacy_signature`, `LEGACY_NONCE_LEN`, `LEGACY_SIGNATURE_LEN`, the fallback branch in `validate`, and the rollout shim note in `rs/kuic/README.md`; update `validate_legacy_keyed_cid_during_rollout` to assert legacy 3+5 CIDs are rejected.
   - Remove `legacy_cid_key` HKDF expansion in `EndpointConfig::build` (including its `#12548` shim comment) and simplify `HashedConnectionIdGenerator::from_reset_keys` to take only `sip_key: [u8; 16]`.
   - `kuic` sits in `version.json` `groups.rust.kuic`; deleting this internal rollout fallback requires no public API change on `kuic`, and bundling it here avoids a standalone `[XS]` PR (its earlier standalone quest was pruned as too small). Relays running `0.22.0..0.22.3` (`kuic 0.1.0..0.1.3`) must step through `0.22.4+` before `0.23` so stateless resets keep validating existing connections during rollout.
2. **`moq-auth` and `@moq/auth` query-JWT attachment rewrite + step 1 of `peer` removal** (Cross-Package Sync across Rust and JS):
   - `rs/moq-auth/src/serve.rs:533-541`: delete the `(Some(_), None) => query_jwt(request)` rewrite branch so an attached credential without an in-band token fails directly with `Denial::MalformedToken` (`0.22.0+` relays already send attached credentials in `request.token`).
   - **Two-step `peer` removal (matching `/quest/0.23/grant-alias-delete.md`)**: `0.22`'s `moq-auth` and `@moq/auth` write `peer: true` beside every `link`, and both readers reject unknown fields (`deny_unknown_fields` at `rs/moq-auth/src/wire.rs:361`, `z.strictObject` at `js/auth/src/contract.ts:291`), so deleting the *read* in `0.23` would break `0.22 auth server -> 0.23 relay` cluster links.
     - In `0.23` (this quest): stop *writing* `peer: true` in `rs/moq-auth/src/wire.rs:415` (`peer: None`) and `js/auth/src/contract.ts:433` (drop `peer: true` synthesis in `spelled`), update `test/mesh-replay/replay.py:682` to emit `{"link": "peer"}` without `"peer": True`, and update `js/auth/api/*.api.md` and tests.
     - Keep *reading* `peer: Option<bool>` in `rs/moq-auth/src/wire.rs:425-430` and `js/auth/src/contract.ts:368,406,432` during `0.23` so `0.23` relays still accept grants from `0.22` auth servers. Update their comments and add a `quest/0.24/` follow-up in the implementing PR to delete the `peer` read in `0.24`.
3. **`moq-net` and `@moq/net` Unix relative `?path=room` setup target shim** (`rs/moq-net/src/lite/setup.rs:367-379`, `js/net/src/lite/setup.ts:65-72`):
   - Replace the temporary `path-noscheme` colon check in both Rust `request_target` and JS `requestTarget` with strict RFC 3986 `path-abempty [ "?" query ]` validation (rejecting non-empty targets that do not start with `/` or `?`, matching the doc comments). Update Rust and JS unit tests that exercise legacy relative targets. Document the `0.22.4+` Unix client prerequisite under `## Impact`.
4. **`moq-net` and `@moq/net` capped recovery `Stall` grace timer** (`rs/moq-net/src/lite/subscriber/fills.rs:766-768,1038-1115,1278-1317`, `js/net/src/lite/fills.ts:613-661`, `js/net/src/lite/subscriber.ts:2802-2924`, `js/net/src/lite/fills.test.ts:224-240`):
   - Delete Rust `struct Stall` + `stall: Option<Stall>` and JS `export class Stall` + `let stall` wiring and test so capped recoveries on both implementations rely on upstream answers directly without carrying a parallel grace timer.
5. **`moq-net` `lite-06 -> lite-07` relay transit dominance index and priority demotion** (`rs/moq-net/src/lite/subscriber/state.rs:898-913`, `rs/moq-net/src/model/origin/table.rs:194-350+`, `rs/moq-net/src/model/origin/scope.rs:180-245`):
   - Delete the transit priority demotion in `Subscriber::new` (`state.rs:898-913`) that shifted non-`Local` pre-`lite-07` links down by one priority step.
   - Delete `legacy_peer`, `legacy_upstream`, `Dominators`, `DominatorSummary`, `DominatorKind`, `DominatorBucket` in `origin/table.rs` and `upstream_visible` / `dominated_by` in `origin/scope.rs` (plus any `lite06_hops_before` / `first_identified_hop` helpers left with zero callers).
   - Rationale: `AGENTS.md` forbids dropping or refusing published wire versions (`moq-lite-06` stays accepted on the wire for `Link::Local` clients and any legacy peer) while scoping rollout interop to the newest and previous relay releases (`0.22` relays already peer over `lite-07`, so no pre-`lite-07` relay participates in a `0.22 <-> 0.23` mesh rollout and the temporary `0.21 -> 0.22` mixed-mesh suppression index no longer pays for its route-table complexity).

Verify:

- `just check`, `just test interop --all`, `moq-auth` / `@moq/auth` contract tests, and `moq-net` / `@moq/net` unit tests pass.
- Mark the PR title with `!` and document under `## Impact` for `MIGRATE.md`: upgrading to `0.23` requires stepping through `0.22.4+` first (for SipHash CIDs and absolute Unix setup targets), `moq-auth`/`@moq/auth` stop emitting `peer: true` (requiring `0.22+` relays that read `link`), and mixed `lite-06`/`lite-07` relay meshes no longer suppress redundant minted claims.

Public API: breaking wire/contract change in `moq-auth` and `@moq/auth` (stops emitting legacy `peer: true`; keeps reading `peer` until `0.24`), internal rollout cleanup in `kuic`, `moq-net`, and `@moq/net`. Wire: tightens SETUP request-target grammar on both Rust and JS (`path-abempty [ "?" query ]`); keeps all published `moq-lite` / `moq-transport` versions intact.

## Related

- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling `0.23` cleanup for `#[deprecated]`, escaped-slash, and boundary-overlap shims
- [Delete foo/** grant alias in 0.23](/quest/0.23/grant-alias-delete.md) - sibling two-step `0.23`/`0.24` grant migration in `moq-auth` and `@moq/auth`
- [Auth limit refusal shim cleanup](/quest/0.23/auth-limit-refusal-023.md) - sibling `0.23` auth refusal cleanup
