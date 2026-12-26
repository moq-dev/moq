# [M] Delete post-0.22 rolling-upgrade shims across kuic, moq-auth, and moq-net

## Goal

Remove five temporary rolling-upgrade compatibility shims that shipped to bridge `0.21 -> 0.22` rollouts and are explicitly marked for deletion at the next version cut, without breaking any published MoQ wire version or `Link::Local` `moq-lite-01..06` clients:

1. `kuic`'s legacy 3+5 `FxHasher` CID layout fallback.
2. `moq-auth` / `@moq/auth`'s pre-0.22 `peer: Option<bool>` grant alias and legacy query-JWT attachment rewrite.
3. `moq-net`'s relative `?path=room` Unix setup target compatibility exception.
4. `moq-net`'s capped recovery `Stall` grace timer workaround for pre-0.22 relays.
5. `moq-net`'s `lite-06 -> lite-07` relay transit `Dominators` index and transit priority demotion.

Non-goals: removing the `lite-07` `Min Age` of `0` shim in `rs/moq-net/src/lite/publisher/subscribe.rs:867-873` (explicitly scheduled for the bump *after* `0.23`); removing `#[deprecated]` APIs or escaped-slash / boundary-overlap shims already tracked in `/quest/0.23/remove-deprecated-apis.md`; removing the `foo/**` grant alias already tracked in `/quest/0.23/grant-alias-delete.md`; dropping support for published `moq-lite-01..06` wire versions.

## Plan

All five shims exist solely to interoperate with pre-0.22 relays during a rolling upgrade. Because `0.22` relays already issue SipHash CIDs, speak `link` and `moq-auth` attachment tokens natively, send absolute Unix setup targets, interpret omitted max delay correctly, and peer over `moq-lite-07`, a `0.22 <-> 0.23` rollout needs none of them (`AGENTS.md` requires newest and previous relay releases to interoperate side-by-side). Keeping them forces every subsequent change to `kuic` CID validation, `moq-auth`/`@moq/auth` grant schemas, and `moq-net`'s origin route table and recovery state machine to preserve dead rollout branches.

Commit to removing all five together in `0.23`:

1. **`kuic` legacy 3+5 `FxHasher` CID layout** (`rs/kuic/src/cid_generator.rs:221-255,290-296,322-338,354-358`, `rs/kuic/src/config/endpoint.rs:185-197`, `rs/kuic/README.md`):
   - Remove `legacy_key` from `HashedConnectionIdGenerator`, `legacy_signature`, `LEGACY_NONCE_LEN`, `LEGACY_SIGNATURE_LEN`, the fallback branch in `validate`, and the rollout shim note in `rs/kuic/README.md`; update `validate_legacy_keyed_cid_during_rollout` to assert legacy 3+5 CIDs are rejected.
   - Remove `legacy_cid_key` HKDF expansion in `EndpointConfig::build` (including its `#12548` shim comment) and simplify `HashedConnectionIdGenerator::from_reset_keys` to take only `sip_key: [u8; 16]`.
   - `kuic` sits in `version.json` `groups.rust.kuic`; deleting this internal rollout fallback requires no public API change on `kuic`, and bundling it here avoids a standalone `[XS]` PR (its earlier standalone quest was pruned as too small).
2. **`moq-auth` and `@moq/auth` pre-0.22 `peer` boolean alias + query-JWT attachment rewrite** (Cross-Package Sync across Rust and JS):
   - `rs/moq-auth/src/wire.rs:391-430` and `rs/moq-auth/src/grant.rs:472-485`: delete `peer: Option<bool>` on `wire::Grant`, the `peer: grant.link.map(|_| true)` emission, the `(wire.link, wire.peer)` reconciliation in `TryFrom<wire::Grant>`, and the `peer_is_an_alias_for_a_link` test.
   - `rs/moq-auth/src/serve.rs:533-541`: delete the `(Some(_), None) => query_jwt(request)` rewrite branch so an attached credential without an in-band token fails directly with `Denial::MalformedToken`.
   - `js/auth/src/contract.ts:363-434` and `js/auth/src/contract.test.ts`: remove `peer` from `GrantWireSchema`, remove the `link`/`peer` refinement and `spelled` `peer: true` synthesis, regenerate `js/auth/api/*.api.md`, and update tests.
3. **`moq-net` Unix relative `?path=room` setup target shim** (`rs/moq-net/src/lite/setup.rs:367-379`):
   - Replace the temporary `path-noscheme` colon check in `request_target` with strict RFC 3986 `path-abempty [ "?" query ]` validation (rejecting non-empty targets that do not start with `/` or `?`, matching the doc comment). Update unit tests that exercise legacy relative targets.
4. **`moq-net` capped recovery `Stall` grace timer** (`rs/moq-net/src/lite/subscriber/fills.rs:766-768,1038-1115,1278-1317`):
   - Delete `struct Stall`, the `stall: Option<Stall>` field on recovery state, and its arm/poll/restart wiring so capped recoveries rely on upstream answers directly without carrying a parallel grace timer.
5. **`moq-net` `lite-06 -> lite-07` relay transit dominance index and priority demotion** (`rs/moq-net/src/lite/subscriber/state.rs:898-913`, `rs/moq-net/src/model/origin/table.rs:194-350+`, `rs/moq-net/src/model/origin/scope.rs:180-245`):
   - Delete the transit priority demotion in `Subscriber::new` (`state.rs:898-913`) that shifted non-`Local` pre-`lite-07` links down by one priority step.
   - Delete `legacy_peer`, `legacy_upstream`, `Dominators`, `DominatorSummary`, `DominatorKind`, `DominatorBucket` in `origin/table.rs` and `upstream_visible` / `dominated_by` in `origin/scope.rs` (plus any `lite06_hops_before` / `first_identified_hop` helpers left with zero callers).
   - Keep `Link::Local` `moq-lite-01..06` client publishing and subscribing fully intact; `moq-lite-06` peering still functions on the wire without the special-case mixed-mesh suppression index.

Verify:

- `just check`, `just test interop --all`, and `moq-auth` / `@moq/auth` contract tests pass.
- Mark the PR title with `!` and list the `moq-auth` / `@moq/auth` `peer` field removal and setup target tightening under `## Impact` for `MIGRATE.md`.

Public API: breaking in `moq-auth` and `@moq/auth` (removal of legacy `peer` field on the wire grant contract); internal rollout cleanup in `kuic` and `moq-net`. Wire: tightens setup target grammar and removes pre-0.22 `moq-auth` `peer` wire alias; keeps all published `moq-lite` / `moq-transport` versions intact.

## Related

- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling `0.23` cleanup for `#[deprecated]`, escaped-slash, and boundary-overlap shims
- [Delete foo/** grant alias in 0.23](/quest/0.23/grant-alias-delete.md) - sibling `0.23` cleanup in `moq-auth` and `@moq/auth`
- [Auth limit refusal shim cleanup](/quest/0.23/auth-limit-refusal-023.md) - sibling `0.23` auth refusal cleanup
