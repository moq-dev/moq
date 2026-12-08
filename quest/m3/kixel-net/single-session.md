# [L] Add pluggable per-request routing and single-session mode to moq-net and @moq/net

## Goal

`moq-net` and `@moq/net` decouple MoQ sessions and `Front`/`resume` track splicing from mesh gossip behind a clean, gossip-free pluggable per-request routing interface, so Kixel mesh gossip (`kixel-00-wip` and `kixel_net::route::Node`) is never required for clustering or single-hop use (`moq-net` still uses `kixel-net`'s sans-IO core types `Path`/`Identity`/`transport`). Three modes work over the same seam: (1) a single `moq-net::Session` (and `@moq/net` equivalent) directly consuming/publishing broadcasts over one connection; (2) a custom embedder or regional CDN supplying its own per-request route resolver (manual, regional, static, or directory-backed, with zero relay-to-relay gossip) while retaining hop-by-hop caching, fan-out, and `Front`/`resume` failover; and (3) `moq-net`'s Kixel adapter plugging `kixel_net::route::Node` into the same interface.

Non-goals: unannounced `moq-transport` `SUBSCRIBE` (split into [ietf-unannounced-subscribe](/quest/0.22.x/ietf-unannounced-subscribe.md)); updating `rs/moq-ffi` and the 6 FFI language wrappers (split into [ffi-single-session](/quest/m3/kixel-net/ffi-single-session.md)).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- ✅ Make single-session point-to-point MoQ first-class in `moq-net` and `@moq/net`, and expose a pluggable per-request routing interface so callers can choose routes manually without requiring Kixel mesh gossip (rejected: keeping routing mandatory on every `Session`; hardcoding `kixel-net` gossip).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split unannounced `moq-transport` `SUBSCRIBE` into [ietf-unannounced-subscribe](/quest/0.22.x/ietf-unannounced-subscribe.md) and split the 6-language `moq-ffi` wrapper rollout into [ffi-single-session](/quest/m3/kixel-net/ffi-single-session.md); gate this quest on a focused `/quest-plan` settling the exact Rust routing trait signature (removing `NodeName` and `FETCH` leaks from the gossip-free trait) and `version.json` `phase = "api"` (rejected: leaving unannounced `SUBSCRIBE` and 6-language FFI bundled inside one `[L]` quest).

Before implementation starts, settle in `/quest-plan`:
- Exact poll-friendly Rust routing trait signature and ownership between `Session` and `origin`, keeping the generic trait free of `kixel-net` `NodeName` leaks and IETF-only `FETCH` methods (keep `NodeName`/claimant filtering on the Kixel adapter/extension rather than forcing every gossip-free router to model Kixel node IDs).
- Reactive route-change notification shape so `Front` and `resume` splice live tracks across route switches within one `Identity`.
- Matching JS `@moq/net` single-session API shape.

Steps (after the trait shape settles and `phase = "api"` opens):
- Implement the routing trait, built-in single-session router, and `kixel_net::route::Node` adapter inside `rs/moq-net` (preserving `kixel-net` having zero dependency on `moq-net`).
- Expose the custom router hook in `rs/moq-relay` (embedding API) so a relay embedder can plug in manual or regional routing without enabling cluster gossip.
- Mirror the single-session API in `js/net` (`@moq/net`) and update `moq-cli` and `doc/`.
- Add integration tests verifying a custom gossip-free per-request router forwarding and failing over subscriptions across two upstream `moq-net` sessions. Run `just check` and `just test interop --all`.

Public API: breaking `moq-net`, `@moq/net`, and `moq-relay` routing/session API changes for `0.23` (`!`). Wire: none.

## Waiting

- Maintainer (action): run a focused `/quest-plan` to settle the exact gossip-free Rust routing trait signature and `Session` vs `origin` ownership (without `NodeName` or `FETCH` leaks) before implementation starts (verify: Plan records the settled trait shape and this wait is deleted).
- Maintainer: open `version.json` `phase = "api"` (verify `version.json` reports `"phase": "api"`).

## Required

- [Extract kixel-net foundation](/quest/m3/kixel-net/extract.md) - supplies sans-IO `kixel-net` route and transport primitives below `moq-net`

## Related

- [Direct unannounced moq-transport SUBSCRIBE](/quest/0.22.x/ietf-unannounced-subscribe.md) - standalone MediaMTX interop split out of this quest
- [Single-session moq-net FFI rollout](/quest/m3/kixel-net/ffi-single-session.md) - follows this quest across `rs/moq-ffi` and all 6 language wrappers
