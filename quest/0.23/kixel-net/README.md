# Split mesh routing into kixel-net with MoQ as its multicast service

## Goal

Extract prefix-based mesh routing and multi-service link framing out of `moq-net` into a standalone open-source `kixel-net` layer below hop-by-hop MoQ (multicast) and native unicast streams and datagrams, while giving `moq-net` a pluggable per-request routing interface so Kixel mesh gossip (`kixel-00-wip`) is never required: callers can use single-session direct routing (including unannounced `SUBSCRIBE` against stock `moq-transport`), custom manual/regional/directory-based clustering with zero gossip, or `kixel-net`'s mesh router. Non-goals for this epic: migrating `kixel.ai`'s private trust, daemon, or apps; changing `0.22.0`; building warm-copy multicast routing; or adding `kixel-net` bindings to `moq-ffi`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):
- **Scope and target cycle:** ✅ full crate, API, and wire split targeting the `0.23` cycle (wire quests wait for `phase = "breaking"`; decided 2026-12-07 by maintainer and kept 2026-12-08 to land the `rs/kixel-net` crate extraction on `main` in the `0.22.x` additive line after `0.22.1`, ignoring `cargo-semver-checks` on `moq-net` re-exports, which `just api-diff` reads as `re-exported` until `moq-net` `0.22.2` is published) (rejected: crate-and-API-only split without `kixel-00-wip`; splitting wire work into `m4`; dropping the split).
- **Repo and naming:** ✅ start `rs/kixel-net` and `js/kixel-net` (`@kixel/net`) inside the `moq-dev/moq` workspace and extract to a standalone public repo once the seam settles, using ALPN `kixel-00-wip` (rejected: creating a separate `kixel-ai/kixel-net` repo upfront; splitting `kixel-route` and `kixel-link` into separate crates upfront).
- **Ownership and wire shape:** ✅ `moq-net` depends on `kixel-net` (never the reverse, so pure unicast apps pull in zero MoQ code and legacy `moq-lite-07` uses `kixel_net::route` as a library with no wire change), single ALPN `kixel-00-wip` with 0 extra RTTs via unified `SETUP` capability negotiation and partitioned stream types, and strip routing messages from `moq-lite-08-wip` (rejected: combined ALPNs like `kixel-00+moq-08`; skipping `moq-lite-08`).
- **Unicast primitives and naming:** ✅ ship native hop-by-hop `stream` and `datagram` forwarding in `kixel-net`, `@kixel/net`, and `moq-relay`, keeping `stream` and `datagram` on the wire/API and reserving `kixel-tcp`/`kixel-udp` for higher-level TCP/UDP proxy layers (rejected: naming wire primitives `kixel-tcp`/`kixel-udp`; deferring unicast forwarding or `@kixel/net` JS).
- **Bindings and legacy IETF extensions:** ✅ keep `moq-ffi` focused on MoQ (adapt to single-session `moq-net` only; defer `kixel-net` FFI), remove the first-party `moq-cluster` binding while retaining its draft for third-party interoperability, drop the planned `draft-lcurley-moq-meta` extension, and drop `draft-lcurley-moq-socket` from IETF submission while keeping `draft-lcurley-moq-hidden` (rejected: exposing `kixel-net` in `moq-ffi` in `0.23`; coupling first-party routing to `moq-cluster`; keeping `moq-meta` or `moq-socket`).
- **Pluggable routing (Kixel gossip optional):** ✅ expose a per-request routing interface in `moq-net` (and embeddable in `moq-relay`) so callers can supply manual, regional, or directory-backed clustering without Kixel gossip, with `moq-net` providing the adapter implementing that interface for `kixel_net::route::Node` (no reverse dependency from `kixel-net` to `moq-net`) (rejected: requiring `kixel-net` gossip for all multi-relay clustering).
- **mDNS follow-up note (2026-12-10, maintainer, `/quest-plan` feature audit):** keep `moq-tokio`'s `mdns` in place for now; consider moving `mdns` to `kixel.ai` when `kixel-net` splits out into its own repo.

This epic's own closing work, once all children merge:
- End-to-end mixed-version cluster, custom-router, and multi-service acceptance tests over real sessions:
  - A mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` falling back to `moq-lite-07`) relay pair verifying MoQ rollout compatibility and multi-hop failover.
  - A `0.23` <-> `0.23` (`kixel-00-wip`) relay pair carrying simultaneous MoQ multicast fan-out, concurrent slow bulk `kixel-net` `stream` transfers (verifying zero media-cache eviction), and unreliable `datagram` forwarding.
  - A direct unannounced `SUBSCRIBE` from a stock `moq-transport` edge client, and a gossip-free regional/manual custom router forwarding `SUBSCRIBE` across plain `moq-lite-08-wip` links.
- Delete `drafts/draft-lcurley-moq-socket.md` once `kixel-net` native `stream`/`datagram` forwarding ships and update `doc/` architecture, concept, relay, and Standards pages to present Kixel (`kixel-net`) as the routing/overlay layer and MoQ as its multicast arm (removing the `0.22` announcements-required caveat and first-party `moq-cluster` implementation references while retaining the third-party interoperability draft).
- Run `just check`, `just drafts check`, and `just test interop --all`.

## Related

- Routing concept page (`doc/concept/routing.md`) - the shipped route layer that moves under `rs/kixel-net`, and the standing route-layer decisions it keeps
- [Cache-aware routing](/quest/0.23/cache-routing/README.md) - multicast-only warm pulls layered on top of Kixel's cold route costs
- [Route health](/quest/0.22.x/route-health/README.md) - metadata-only standby failover on MoQ tracks
