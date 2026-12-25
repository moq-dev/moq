# Split mesh routing into kixel-net with MoQ as its multicast service

## Goal

Complete the `kixel-net` and `kixel-00-wip` transition for `0.23` on top of the 0.22.x additive Rust MVPs (`Service::Stream`, U2 equal-cost balancing, `Service::Datagram`, `Service::Moq`, and `Service::MoqPush`): ship `@kixel/net` (`js/kixel-net`, edge/claims-only mode), `@kixel/net` `Service::Datagram`, and `@moq/net` over `@kixel/net` with full Rust<->JS interop, strip relay routing out of `moq-lite-08-wip` and flip `moq-relay`'s `[kixel]` default to on (retaining `moq-lite-07` fallback permanently per `AGENTS.md`), remove first-party `moq-cluster`, delete `drafts/draft-lcurley-moq-socket.md`, and update `doc/`. Non-goals for this epic: migrating `kixel.ai`'s private trust, daemon, or apps; building warm-copy multicast routing; or adding `kixel-net` bindings to `moq-ffi`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
- **Scope and target cycle:** ✅ full crate, API, and wire split targeting the `0.23` cycle (with `rs/kixel-net` crate extraction landed first on `main` in `0.22.x`) (rejected: crate-and-API-only split without `kixel-00-wip`; splitting wire work into `m4`; dropping the split).
- **Repo and naming:** ✅ start `rs/kixel-net` and `js/kixel-net` (`@kixel/net`) inside the `moq-dev/moq` workspace and extract to a standalone public repo once the seam settles, using ALPN `kixel-00-wip` (rejected: creating a separate `kixel-ai/kixel-net` repo upfront; splitting `kixel-route` and `kixel-link` into separate crates upfront).
- **Ownership and wire shape:** ✅ `moq-net` depends on `kixel-net` (never the reverse, so pure unicast apps pull in zero MoQ code and legacy `moq-lite-07` uses `kixel_net::route` as a library with no wire change), single ALPN `kixel-00-wip` with 0 extra RTTs via unified `SETUP` capability negotiation and partitioned stream types, and strip routing messages from `moq-lite-08-wip` (rejected: combined ALPNs like `kixel-00+moq-08`; skipping `moq-lite-08`).
- **Unicast primitives and naming:** ✅ ship native hop-by-hop `stream` and `datagram` forwarding in `kixel-net`, `@kixel/net`, and `moq-relay`, keeping `stream` and `datagram` on the wire/API and reserving `kixel-tcp`/`kixel-udp` for higher-level TCP/UDP proxy layers (rejected: naming wire primitives `kixel-tcp`/`kixel-udp`; deferring unicast forwarding or `@kixel/net` JS).
- **Bindings and legacy IETF extensions:** ✅ keep `moq-ffi` focused on MoQ (adapt to single-session `moq-net` only; defer `kixel-net` FFI), remove the first-party `moq-cluster` binding while retaining its draft for third-party interoperability, drop the planned `draft-lcurley-moq-meta` extension, and drop `draft-lcurley-moq-socket` from IETF submission while keeping `draft-lcurley-moq-hidden` (rejected: exposing `kixel-net` in `moq-ffi` in `0.23`; coupling first-party routing to `moq-cluster`; keeping `moq-meta` or `moq-socket`).
- **Pluggable routing (Kixel gossip optional):** ✅ expose a per-request routing interface in `moq-net` (and embeddable in `moq-relay`) so callers can supply manual, regional, or directory-backed clustering without Kixel gossip, with `moq-net` providing the adapter implementing that interface for `kixel_net::route::Node` (no reverse dependency from `kixel-net` to `moq-net`) (rejected: requiring `kixel-net` gossip for all multi-relay clustering).
- **mDNS follow-up note (2026-12-10, maintainer, `/quest-plan` feature audit):** keep `moq-tokio`'s `mdns` in place for now; consider moving `mdns` to `kixel.ai` when `kixel-net` splits out into its own repo.

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656), with Neon advice):
- ✅ Split the semver-additive Rust MVP (auth grants across `kixel-net`/`moq-auth`/`@moq/auth`, `kixel-00-wip` wire + draft, `Service::Stream` unicast forwarding with action-stream verdicts and dialer metadata, and opt-in MoQ-over-`kixel-00-wip` behind default-off `[kixel]` config at the transport boundary) into `0.22.x` (the `Service::Datagram` Rust MVP and U2 balancing deferrals are superseded below) (rejected: parking all `kixel-net` wire work in `0.23`).

Decided 2026-12-25 (maintainer):
- ✅ Move U2 equal-cost `Service::Stream` balancing (shipped in [moq-dev/moq#14068](https://github.com/moq-dev/moq/pull/14068)) and split the additive Rust MVP of `Service::Datagram` ([kixel-unicast-datagram.md](/quest/0.22.x/kixel-unicast-datagram.md)) and N:1 `Service::MoqPush` ([moq-dev/moq#14067](https://github.com/moq-dev/moq/pull/14067), [kixel-moq-push.md](/quest/0.22.x/kixel-moq-push.md)) into `0.22.x` behind default-off `[kixel]`, leaving `@kixel/net` JS (`js-kixel-net.md` and `unicast-datagram.md`), `moq-lite-08-wip` + `[kixel]` default flip (`lite-08-and-defaults.md`), and `drop-moq-cluster.md` here in `0.23` (rejected: keeping Rust `Service::Datagram` and U2 balancing in `0.23`).

## Related

- [Add N:1 anycast Service::MoqPush (LISTEN/PUBLISH) to kixel-00-wip, moq-net, and opt-in moq-relay](/quest/0.22.x/kixel-moq-push.md) - `0.22.x` additive Rust MVP of N:1 anycast MoQ push (`Service::MoqPush`, gated by `push`/`listen` grants) over `kixel-00-wip`
- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip, JS, and IETF moq-transport](/quest/0.23/moq-publish.md) - `0.23` N:1 anycast MoQ push completion (`moq-lite-08-wip`, `@kixel/net`/`@moq/net` JS, and standard IETF `moq-transport` `SUBSCRIBE_TRACKS`)
- Routing concept page (`doc/concept/routing.md`) - the shipped route layer that moves under `rs/kixel-net`, and the standing route-layer decisions it keeps
- [Cache-aware routing](/quest/0.23/cache-routing/README.md) - multicast-only warm pulls layered on top of Kixel's cold route costs
