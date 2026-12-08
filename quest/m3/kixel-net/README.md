# Split mesh routing into kixel-net with MoQ as its multicast service

## Goal

Extract prefix-based mesh routing and multi-service link framing out of `moq-net` into a standalone open-source `kixel-net` / `kixel-wire` layer alongside hop-by-hop MoQ (multicast) and native unicast streams and datagrams, while giving `moq-net` a pluggable per-request routing interface so Kixel mesh gossip (`kixel-00-wip`) is never required: callers can use single-session direct routing, custom manual/regional/directory-based clustering with zero gossip, or `kixel-net`'s mesh router. Non-goals for this epic: migrating `kixel.ai`'s private trust, daemon, or apps; changing `0.22.0`; building warm-copy multicast routing; adding `kixel-net` bindings to `moq-ffi`; running MoQ over `kixel-00-wip` in JS `@moq/net` (browsers use `moq-lite-08-wip`); or enabling unicast forwarding by default in `moq-relay`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- **Scope and target cycle:** ✅ full crate, API, and wire split targeting the `0.23` cycle in `m3` (wire quests wait for `phase = "wire"` after the `0.22.0` cut re-split) (rejected: crate-and-API-only split without `kixel-00-wip`; splitting wire work into `m4`; dropping the split).
- **Repo and naming:** ✅ start `rs/kixel-net` and `js/kixel-net` (`@kixel/net`) inside the `moq-dev/moq` workspace and extract to a standalone public repo once the seam settles, using ALPN `kixel-00-wip` (rejected: creating a separate `kixel-ai/kixel-net` repo upfront; splitting `kixel-route` and `kixel-link` into separate crates upfront; amended 2026-12-07 below to split `rs/kixel-wire` beside `rs/moq-wire`).
- **Ownership and wire shape:** ✅ `moq-net` depends on `kixel-net` (never the reverse, so pure unicast apps pull in zero MoQ code and legacy `moq-lite-07` uses `kixel_net::route` as a library with no wire change), single ALPN `kixel-00-wip` with 0 extra RTTs via unified `SETUP` capability negotiation and partitioned stream types, and strip routing messages from `moq-lite-08-wip` (rejected: combined ALPNs like `kixel-00+moq-08`; skipping `moq-lite-08`).
- **Unicast primitives and naming:** ✅ ship native hop-by-hop `stream` and `datagram` forwarding in `kixel-net`/`kixel-wire`, `@kixel/net`, and as an opt-in/embedder-only seam in `moq-relay`, keeping `stream` and `datagram` on the wire/API and reserving `kixel-tcp`/`kixel-udp` for higher-level TCP/UDP proxy layers (rejected: naming wire primitives `kixel-tcp`/`kixel-udp`; deferring unicast forwarding or `@kixel/net` JS).
- **Bindings and legacy IETF extensions:** ✅ keep `moq-ffi` focused on MoQ (adapt to single-session `moq-net` only; defer `kixel-net` FFI), drop `moq-cluster`, drop the planned `draft-lcurley-moq-meta` extension, and drop `draft-lcurley-moq-socket` from IETF submission while keeping `draft-lcurley-moq-hidden` (rejected: exposing `kixel-net` in `moq-ffi` in `0.23`; keeping `moq-cluster` for `openmoq` interop; keeping `moq-meta` or `moq-socket`).
- **Pluggable routing (Kixel gossip optional):** ✅ expose a per-request routing interface in `moq-net` (and embeddable in `moq-relay`) so callers can supply manual, regional, or directory-backed clustering without Kixel gossip, with `moq-net` providing the adapter implementing that interface for `kixel_net::route::Node` (no reverse dependency from `kixel-net` to `moq-net`) (rejected: requiring `kixel-net` gossip for all multi-relay clustering).

Decided 2026-12-07 (maintainer, `/quest-plan`):
- **Crate stack & build isolation (superseding the 2026-12-06 single-crate link choice above):** ✅ keep `rs/kixel-net` strictly sans-IO core primitives and `route/` below `moq-net` (matching [moq-dev/moq#11083](https://github.com/moq-dev/moq/pull/11083)), put the async `kixel-00-wip` wire codec and link driver in a sibling crate (`rs/kixel-wire`) beside `rs/moq-wire` so wire edits never trigger a 41-crate rebuild cascade through `moq-net`, gate all wire quests explicitly on `version.json` `phase = "wire"`, keep unicast forwarding opt-in/embedder-only outside default `moq-relay`, and update `AGENTS.md` to record the 2026-12-06 exception (rejected: putting `kixel-00-wip` wire inside `rs/kixel-net` below `moq-net`; moving `wire.md`/`unicast.md` to `kixel-ai/kixel.ai`; dropping the epic past `#11083`).
- **Splits & wire requirements:** ✅ split unannounced `moq-transport` `SUBSCRIBE`/`FETCH` out of `single-session.md` into [ietf-unannounced-subscribe](/quest/0.22.x/ietf-unannounced-subscribe.md) (unblocked, `0.22.x` patch-safe), split the 7-language `moq-ffi` wrapper rollout into [ffi-single-session](/quest/m3/kixel-net/ffi-single-session.md), gate `single-session.md` on settling the Rust routing trait (without `NodeName`/`FETCH` leaks), require `rs/moq-auth`/`js/auth` (`dial`/`accept`) sync, service-scoped `route::Router`, and unicast datagram flow-setup control stream in `wire.md`/`unicast.md`, and drop JS `@moq/net`-over-`kixel-00-wip` from `moq-service.md` (browsers speak `moq-lite-08-wip`; `@kixel/net` covers unicast only) (rejected: keeping JS `@moq/net`-over-`kixel-00-wip`; leaving `single-session.md` and `moq-service.md` unsplit).

This epic's own closing work, once all children merge:
- End-to-end mixed-version cluster, custom-router, and multi-service acceptance tests over real sessions:
  - A mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` falling back to `moq-lite-07`) relay pair verifying MoQ rollout compatibility and multi-hop failover.
  - A `0.23` <-> `0.23` (`kixel-00-wip`) relay pair carrying simultaneous MoQ multicast fan-out, concurrent slow bulk `kixel-wire` `stream` transfers (verifying zero media-cache eviction), and unreliable `datagram` forwarding.
  - A gossip-free regional/manual custom router forwarding `SUBSCRIBE` across plain `moq-lite-08-wip` links.
- Delete `drafts/draft-lcurley-moq-socket.md` once `kixel-wire` native `stream`/`datagram` forwarding ships and update `doc/` architecture, concept, relay, and Standards pages to present Kixel (`kixel-net`/`kixel-wire`) as the routing/overlay layer and MoQ as its multicast arm (removing `moq-cluster` docs).
- Run `just check`, `just drafts check`, and `just test interop --all`.

## Related

- [Unannounced moq-transport SUBSCRIBE and FETCH](/quest/0.22.x/ietf-unannounced-subscribe.md) - standalone MediaMTX interop split out of `single-session.md`
- [Cluster routing](/quest/m3/cluster-routing/README.md) - route-layer behaviors that move under `rs/kixel-net`
- [Cache-aware routing](/quest/m3/cache-routing/README.md) - multicast-only warm pulls layered on top of Kixel's cold route costs
- [Route health](/quest/m3/route-health/README.md) - metadata-only standby failover on MoQ tracks
- [Standards announcements note](/quest/m3/ietf-require-announcements-doc.md) - `0.22` caveat superseded by `ietf-unannounced-subscribe.md`
