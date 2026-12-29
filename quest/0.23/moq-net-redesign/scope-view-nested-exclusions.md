# [S] Add exclude_nested, exclude_nested_exact, and prefix-scoped exclude_hidden to rattle/scope_view and route_node

## Goal

Extend `rattle/scope_view` and `rattle/route_node` to support all three withheld-path rules from legacy `OriginScope::withheld` (`rs/moq-net/src/model/origin/producer.rs:825-852` and `rs/moq-relay/src/cluster.rs:497-504`):

1. **Arbitrary-depth segment exclusions (`exclude_nested`)**, e.g., denying `.stats` at any depth.
2. **Suffix-only exclusions with relay route passthrough (`exclude_nested_exact`)**, e.g., denying `.stats/node/<me>` for local serving while still exchanging routes over relay links.
3. **Prefix-scoped hidden exclusions (`exclude_hidden(prefix)`)**, e.g., denying dot-paths beneath `robot/d` while allowing dot-paths elsewhere in the grant (replacing/generalizing `Layer`'s single whole-layer `hidden: bool`).

Prove monotonicity, non-escalation, and `Permits` soundness in 64-bit Rattle MIR so [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) preserves both [#14789](https://github.com/moq-dev/moq/pull/14789)'s `ANT-2026-2X7Z6BIO` security fix and per-prefix `publish.exclude_hidden` grants cleanly inside Rattle with no ad-hoc Rust bypasses.

Non-goals: cutting `rs/moq-net` over (handled by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)), changing `moq-relay` stats level publishing semantics, or exposing new `moq-ffi` scope methods.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Add `exclude_nested`, `exclude_nested_exact`, and prefix-scoped `exclude_hidden` to `rattle/scope_view` and `rattle/route_node` ahead of `cutover-rs.md` (and gate `cutover-rs.md` on it) so every shipped publish restriction stays enforced by the proven Rattle scope engine rather than being lost or re-implemented ad hoc in Rust wrappers.

### Evidence

- `rs/moq-relay/src/cluster.rs:496-505` applies all three rules from `OriginScope::withheld` (`rs/moq-net/src/model/origin/producer.rs:825-852`):
  - `exclude_nested(name)`: rejects any path in which `name` occurs as contiguous whole segments at any depth (e.g., `.stats` rejects `.stats/node/a` and `room/.stats/node/a`).
  - `exclude_nested_exact(name)`: rejects any path ending in `name` as whole segments (e.g., `.stats/node/me` rejects `room/.stats/node/me` while still allowing `room/.stats/node/other`), and unlike other exclusions still permits relay route exchange through the producer while refusing to serve matching paths locally.
  - `exclude_hidden(prefix)`: rejects any hidden (leading-`.`) segment beneath `prefix` while still allowing hidden segments outside `prefix` (e.g., `publish.exclude_hidden = ["robot/d"]` blocks `robot/d/.socket` without hiding dot-paths elsewhere in the grant).
- `rattle/scope_view/src/scope.rt:88-107` currently models `Layer { base, prefixes, exact, excluded: Prefixes, hidden: bool }` with prefix-only `excluded` and a single whole-layer `hidden: bool`, which cannot express any of these three rules.
- `rattle/scope_view/src/scope.rt:243` (`Scopes::allows_all`) currently answers two questions that `nested_exact` splits:
  - `RouteNode::connect` (`rattle/route_node/src/peers.rt:171`) and `RouteNode::rescope_peer` (`peers.rt:404`) use it to decide whether a routing link is permitted.
  - `limit_of` (`peers.rt:566`, used by `connect`, `rescope_peer`, and `locals.rt:244`) uses it to decide whether `self.node.limit(...)` can be omitted (`None`).

### Steps

1. **Extend `rattle/scope_view` (`src/scope.rt`, `specs/`, `proofs/`):**
   - Add bounded matchers on `Rules` / `Layer` for `nested` (whole-segment subsequence at any depth), `nested_exact` (whole-segment suffix), and prefix-scoped `hidden_excluded: Prefixes` (forbidding any hidden segment strictly beneath a matched prefix, generalizing or complementing `hidden: bool`), keeping `#![never_panics]` and `#![total]` and zero dependency on `moq_*`.
   - Ensure `Layer::allows` and `ScopeView::allows` reject paths matching `nested`, `nested_exact`, or prefix-scoped `hidden_excluded` monotonically across derived child scopes (a child scope can never widen away an ancestor's exclusion).
   - **Split `allows_all` vs routing-link eligibility cleanly:**
     - `Scopes::allows_all(scope)` MUST return `false` whenever any layer in the chain has `nested`, `nested_exact`, or prefix-scoped `hidden_excluded` rules, so `limit_of` ALWAYS returns `Some(ScopeView)` and the router enforces every exclusion on both local routes and relay links.
     - Add a dedicated predicate (e.g., `Scopes::allows_routing(scope)`) that mirrors `allows_all` **except** ignoring `nested_exact` (while still requiring empty `base`, `prefixes.matches("")`, `hidden == true`, and empty `excluded`, `nested`, and `hidden_excluded`), so relay links carrying `exclude_nested_exact(".stats/node/<me>")` are still admitted by `RouteNode::connect` and `rescope_peer`.
   - Extend `rattle/scope_view/specs/` and `proofs/` so `Permits`, derivation monotonicity, and `Scope::revoke` / narrowing revocation continue to prove in 64-bit Rattle MIR.
2. **Wire through `rattle/route_node` and `rattle/route_cases`:**
   - Update `RouteNode::connect` (`peers.rt:171`) and `RouteNode::rescope_peer` (`peers.rt:404`) to check `allows_routing(grants.publish) && allows_all(grants.subscribe)` (or `allows_routing` symmetrically where appropriate) while keeping `limit_of` backed by strict `allows_all` so `self.node.limit(...)` is always installed when `nested_exact`, `nested`, or `hidden_excluded` is present.
   - Add unit and randomized/klaw tests in `rattle/route_cases` covering:
     - `.stats` blocked at root and arbitrary depths (`exclude_nested`).
     - Relay link with `exclude_nested_exact(".stats/node/<me>")` connecting cleanly (not returning `Error::Role`), refusing to serve `<any>/.stats/node/<me>` locally, and still passing through `<any>/.stats/node/<other>` routes.
     - Prefix-scoped `exclude_hidden("robot/d")` blocking `robot/d/.socket` while permitting `.meta` or `other/.socket` outside `robot/d`.
     - Dynamic narrowing/revocation preserving monotonicity across nested derived scopes.
3. **Refresh MIR and verify:**
   - Run `snek prove --write` and `snek upload` (`SNEK_R2_*` from `bws`) for all affected harnesses (`route_cases`, `bridge_cases`, `ietf_cases`, `lite08_cases`, and any downstream crate whose `sources.sha256` changes).
   - Verify `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust` (including ASan and Miri), and `just ci`.

Public API: none (Rattle core crates only; wired into `rs/moq-net` by `cutover-rs.md`). Wire: none.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - consumes this capability to preserve `#14789` and `exclude_hidden`
- [Dynamic origin scoping and broadcast ownership](/quest/0.23/origin-scope/README.md) - `origin::View` / `origin::Scope` surface backed by `scope_view`
- [#14789](https://github.com/moq-dev/moq/pull/14789) - security fix (`ANT-2026-2X7Z6BIO`) that introduced `exclude_nested` and `exclude_nested_exact`

## Hosts

- linux - `snek prove --check` and MIR upload run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
