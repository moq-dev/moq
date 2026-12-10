# [S] Resolve exportable unmarked claims in kixel-net Router::stands for scoped upstreams

## Goal

In `kixel-net`, `Router::stands` selects the best claim a scoped upstream port is allowed to receive (resolving among unmarked exportable claims rather than picking a closer marked claim and then dropping it), and `moq-net` widens [moq-dev/moq#11233](https://github.com/moq-dev/moq/pull/11233)'s lite-06 peer-route dominance rule from the closest claimant alone to every claimant's unmarked exported way, with regression tests in both crates. Non-goals: changing wire encoding or `kixel-net` / `moq-net` public APIs.

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11236](https://github.com/moq-dev/moq/issues/11236)): ✅ fix in `0.22.0` so scoped upstreams see unmarked fallback claimants and `moq-net` removes the redundant minted-claim workaround left by `#11233`.

Context: follow-up from [moq-dev/moq#11233](https://github.com/moq-dev/moq/pull/11233), which restricted peer-learned lite-06 route dominance to `exported && primary` only because `Router::stands` refused a closer marked claim without falling back to a non-closest claimant's unmarked way.

Guidance:

1. **`kixel-net` (`rs/kixel-net/src/route/relay.rs`)**: In `Router::stands` (`relay.rs:3356-3409`), `shown` already filters out claimants hidden from `port.view_local` before calling `self.resolve(identity, tier, shown)` and the unreachable/gone fallbacks. Extend the selection for `port.upstream` (when `!self.forwards` or when the claim crossed a mark and `Claim::exported` would refuse it toward an upstream port) so `stands` resolves the closest claimant whose claim is actually exportable to `peer`, matching what routing upstreams already learn via `Router::offer_for`. Verify the unreachable-claim fallback and `self.gone` debounce branch keep the same upstream exportability rule and never leak a marked claim upstream.
2. **`moq-net` (`rs/moq-net/src/model/origin.rs` and tests)**: Once `Router::stands` exports the best unmarked claimant to scoped upstreams, widen `DominatorSummary::of` and `dominated_by` so any claimant's unmarked exported way (not only `primary`) suppresses a peer-learned lite-06 route, eliminating the redundant minted claim on routing upstreams noted in `#11233`.
3. **Verify**: Add unit/property tests in `rs/kixel-net` showing a scoped upstream receives the unmarked non-closest claimant when the closest claimant's best way is marked (and withdraws cleanly when it goes away), update `#11233`'s dominance tests in `rs/moq-net` for the widened rule, and run `just check` plus `just test route-proof` if any algebra helpers are touched.

Public API: none. Wire: none.

## Closes

- [#11236](https://github.com/moq-dev/moq/issues/11236)

## Related

- [Clean up kixel-net extraction regressions, verify paths, and leaked helpers](/quest/0.22.x/kixel-net-extraction-cleanups.md) - sibling `kixel-net` work
