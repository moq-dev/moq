# [M] Remove first-party moq-cluster, delete moq-socket draft, and update docs

## Goal

The first-party `moq-cluster` implementation (`HOP_ID` `0x40B54`, `RELAY_COST`, `HOP_PATH`, and `ROUTE_COST` over IETF `moq-transport`) is removed from `rs/moq-net`, `js/net`, and tests while `drafts/draft-lcurley-moq-cluster.md` remains as an interoperable proposal for third-party CDNs; `drafts/draft-lcurley-moq-socket.md` is deleted now that `kixel-net` native `stream` and `datagram` forwarding replaces it; `doc/` is updated to present Kixel (`kixel-net`) as the routing/overlay layer and MoQ as its multicast service; and end-to-end mixed-version and multi-service acceptance tests pass.

## Plan

Updated 2026-12-17 (maintainer): remove the first-party binding once `kixel-00-wip` replaces the IETF mesh gossip wire, but retain the draft and its allocated code points for third-party CDN interoperability.

Updated 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656)): fold the `0.23/kixel-net` closing cleanup (`drafts/draft-lcurley-moq-socket.md` deletion, `doc/` updates, and final mixed-version + multi-service acceptance verification) into this final `0.23` quest.

Steps:
- Delete `rs/moq-net/src/ietf/cluster.rs`, its setup/namespace/publish-namespace hooks, and any `moq-cluster`-only routing code in `rs/moq-net/src/ietf/` and `rs/moq-net/src/model/origin.rs`.
- Delete the corresponding `moq-cluster` setup/advert logic in `js/net/src/ietf/`.
- Enforce `moq-transport` as edge-only in relay cluster configuration and forwarding (refuse `moq-transport` on cluster peer dials and prevent `moq-transport` sessions from forming relay-to-relay announcement loops without `HOP_PATH`).
- Keep `drafts/draft-lcurley-moq-cluster.md` and its references as the third-party interoperability proposal, retaining the five allocated code-point rows (`0x40B54`, `0x40B56`, `0x40B57`, `0x40B58`, and `0x40B76`) and updating its `Implementation Status` entry to note that the first-party binding was removed while the third-party proposal remains.
- Confirm `draft-ietf-moq-transport` draft-23 `NAMESPACE` empty parameter block decoding still conforms to Section 9.15 without `moq-cluster`.
- Delete `drafts/draft-lcurley-moq-socket.md` and update `doc/` architecture, concept, relay, and Standards pages to present Kixel (`kixel-net`) as the routing/overlay layer and MoQ as its multicast service (removing the `0.22` announcements-required caveat and first-party `moq-cluster` implementation references while keeping the third-party interoperability draft).
- Verify end-to-end acceptance across real sessions: a `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` with `moq-lite-07` fallback) relay pair, a `0.23` <-> `0.23` (`kixel-00-wip`) pair carrying simultaneous MoQ multicast fan-out, slow bulk `stream` transfers (zero media-cache eviction), and unreliable `datagram` forwarding, plus direct unannounced `SUBSCRIBE` from stock `moq-transport` and gossip-free custom routing across `moq-lite-08-wip`.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: removes any first-party `moq-cluster`-specific options if exposed. Wire: removes their negotiation from this repository's `moq-transport` binding while retaining the draft-defined code points for third-party implementations.

## Required

- [Add moq-lite-08-wip and enable kixel-00-wip by default](/quest/0.23/kixel-net/lite-08-and-defaults.md) - promotes `kixel-00-wip` to the default relay mesh wire before removing `moq-cluster` (Rust `Service::Datagram` already shipped in [moq-dev/moq#14069](https://github.com/moq-dev/moq/pull/14069), so deleting `drafts/draft-lcurley-moq-socket.md` does not wait on browser `@kixel/net` datagram parity)
