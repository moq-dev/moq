# [L] Add pluggable per-request routing and single-session unannounced SUBSCRIBE to moq-net

## Goal

`moq-net` decouples MoQ sessions and `Front`/`resume` track splicing from mesh gossip behind a pluggable per-request routing interface, so Kixel mesh gossip (`kixel-01-wip` and `kixel_net::route::Node`) is never required for clustering or single-hop use (`moq-net` still uses `kixel-net`'s core types `Path`/`Identity`/`transport`). Three modes work over the same seam: (1) a single `moq-net::Session` (and `@moq/net` / `moq-ffi` equivalent) directly sends `SUBSCRIBE`, `FETCH`, and `TRACKS` without prior `PUBLISH_NAMESPACE` or `SUBSCRIBE_NAMESPACE` (interoperating with stock `moq-transport` servers such as MediaMTX); (2) a custom embedder or regional CDN supplies its own per-request route resolver (manual, regional, static, or directory-backed, with zero relay-to-relay gossip) while retaining hop-by-hop caching, fan-out, and `Front`/`resume` failover when routes change; and (3) `moq-net`'s Kixel adapter plugs `kixel_net::route::Node` into the same interface for automatic path-vector mesh routing.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- ✅ Make single-session point-to-point MoQ first-class in `moq-net`, `@moq/net`, and `moq-ffi` (fixing direct unannounced `SUBSCRIBE` against stock `moq-transport`), while keeping `moq-ffi` focused on MoQ and deferring `kixel-net` FFI bindings (rejected: keeping routing mandatory on every `Session`; exposing `kixel-net` routing and unicast APIs in `moq-ffi` in `0.23`).
- ✅ Expose a pluggable per-request routing interface in `moq-net` so callers can choose routes manually per `SUBSCRIBE`/`FETCH`/`TRACKS`/`DATAGRAMS` (e.g., regional or control-plane-driven clustering without gossip) without requiring Kixel mesh gossip (rejected: hardcoding `kixel-net` gossip as the only multi-session router).

This quest changes public API only (no wire changes), so it can land during `phase = "api"` after `extract.md`.

Steps:
- Define a minimal, poll-friendly routing trait / interface in `rs/moq-net` whose request carries `(path, identity?, pinned_node?, exclude_peer?)` (preserving pinned claimant selection and ingress-peer loop exclusion from `poll_node_filter` when forwarding) and resolves to a local broadcast, an upstream `Session`/source (with reactive route-change notifications so `Front` and `resume` can splice live tracks across switches within one `Identity`), or a refusal, without assuming any gossip protocol or `kixel_net::route::Node`. Keep the `kixel_net::route::Node` adapter implementing this trait inside `moq-net` so `kixel-net` never depends on `moq-net`.
- Implement the built-in single-session router (`Session` directly consuming/publishing broadcasts over one connection) and decouple `rs/moq-net/src/model/origin.rs`, `session.rs`, `client.rs`, and `server.rs` from mandatory mesh routing.
- Allow a single-session consumer to issue `SUBSCRIBE` / `FETCH` / `TRACKS` directly for a named broadcast path even when the peer sent no `PUBLISH_NAMESPACE` and refuses `SUBSCRIBE_NAMESPACE`.
- Expose the custom router hook in `rs/moq-relay` (embedding API) so a relay embedder can plug in manual or regional routing without enabling cluster gossip.
- Mirror the single-session API in `js/net` (`@moq/net`) and update `rs/moq-ffi` plus all language wrappers (`py/`, `swift/`, `kt/`, `go/`, `dart/`, `cpp/moq/`) per Cross-Package Sync without adding `kixel-net` FFI bindings.
- Update `moq-cli` and `doc/` (removing the `0.22` announcements-required limitation on the Standards page once single-session unannounced `SUBSCRIBE` works).
- Add integration tests verifying (a) direct unannounced `SUBSCRIBE` and `FETCH` against a `moq-transport` server that refuses `SUBSCRIBE_NAMESPACE`, and (b) a custom gossip-free per-request router forwarding and failing over subscriptions across two upstream `moq-net` sessions. Run `just check` and `just test interop --all`.

Public API: breaking `moq-net`, `@moq/net`, `moq-ffi`, and `moq-relay` routing/session API changes for `0.23` (`!`). Wire: none.

## Required

- [Extract kixel-net foundation](/quest/m3/kixel-net/extract.md) - supplies `kixel-net` route and transport primitives below `moq-net`

## Related

- [Document announcements requirement](/quest/m3/ietf-require-announcements-doc.md) - `0.22` Standards page note superseded by this quest in `0.23`
