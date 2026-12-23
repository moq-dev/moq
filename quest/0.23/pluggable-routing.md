# [M] Pluggable per-request routing (origin::Resolver) when a consumer needs it

## Goal

Expose a clean per-request routing interface (`origin::Resolver` / `moq_relay::Config::resolver`) once a concrete consumer (`moq.pro` or `kixel-net/moq-service`) needs non-gossip routing, without leaking low-level internal predicates prematurely on `moq-net`'s public API.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ revert [moq-dev/moq#12742](https://github.com/moq-dev/moq/pull/12742) from `0.22.x` (tracked in [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279); `moq.pro` has no usage of `origin::Resolver` or `Request<Missing>`) and re-introduce pluggable routing in `0.23` once a concrete consumer exercises the API shape.

- Revisit `#12742`'s `origin::Resolver` / `Request<Missing>` shape when `kixel-net/moq-service` or `moq.pro` adopts it, trimming internal-only predicates from the public API.

Public API: `0.23` `moq-net` / `moq-relay` routing resolver. Wire: none.
