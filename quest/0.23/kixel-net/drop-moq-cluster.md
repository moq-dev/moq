# [M] Remove first-party moq-cluster from moq-net and @moq/net

## Goal

The first-party `moq-cluster` implementation (`HOP_ID` `0x40B54`, `RELAY_COST`, `HOP_PATH`, and `ROUTE_COST` over IETF `moq-transport`) is removed from `rs/moq-net`, `js/net`, and tests, while `drafts/draft-lcurley-moq-cluster.md` remains as an interoperable proposal for third-party CDNs. IETF `moq-transport` is a single-route edge compatibility layer in this repository while Kixel (`kixel-00-wip`, plus the temporary `moq-lite-07` shim) owns first-party mesh gossip routing (and custom non-gossip routers may still cluster over plain `moq-lite-08-wip` links).

## Plan

Updated 2026-12-17 (maintainer): remove the first-party binding once `kixel-00-wip` replaces the IETF mesh gossip wire, but retain the draft and its allocated code points for third-party CDN interoperability. This is wire work for `0.23` when `version.json` sets `phase = "breaking"`.

Steps:
- Delete `rs/moq-net/src/ietf/cluster.rs`, its setup/namespace/publish-namespace hooks, and any `moq-cluster`-only routing code in `rs/moq-net/src/ietf/` and `rs/moq-net/src/model/origin.rs`.
- Delete the corresponding `moq-cluster` setup/advert logic in `js/net/src/ietf/`.
- Enforce `moq-transport` as edge-only in relay cluster configuration and forwarding (refuse `moq-transport` on cluster peer dials and prevent `moq-transport` sessions from forming relay-to-relay announcement loops without `HOP_PATH`).
- Keep `drafts/draft-lcurley-moq-cluster.md` and its references as the third-party interoperability proposal. Keep the five allocated code-point rows (`0x40B54`, `0x40B56`, `0x40B57`, `0x40B58`, and `0x40B76`) reserved to this draft.
- Update the draft's `Implementation Status` entry to record that the first-party binding was removed while the third-party proposal remains.
- Confirm `draft-ietf-moq-transport` draft-23 `NAMESPACE` empty parameter block decoding still conforms to Section 9.15 without `moq-cluster`.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: removes any first-party `moq-cluster`-specific options if exposed. Wire: removes their negotiation from this repository's `moq-transport` binding while retaining the draft-defined code points for third-party implementations.

## Required

- [MoQ over kixel-00-wip](/quest/0.23/kixel-net/moq-service.md) - replaces the IETF gossip wire with `kixel-00-wip` mesh routing before removing `moq-cluster`

## Related

- [Range FETCH](/quest/0.22.x/ietf-range-fetch.md) - `moq-transport` upstream range `FETCH` proxying remains for edge-to-relay links once relay-to-relay `moq-transport` clustering is removed
