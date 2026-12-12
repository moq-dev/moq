# [M] Remove moq-cluster from moq-net, @moq/net, and drafts

## Goal

`draft-lcurley-moq-cluster` (`HOP_ID`, `RELAY_COST`, `HOP_PATH`, `ROUTE_COST` over IETF `moq-transport`) is removed from `rs/moq-net`, `js/net`, tests, docs, and `drafts/`, leaving IETF `moq-transport` strictly as a single-route edge compatibility layer while Kixel (`kixel-00-wip`, plus the temporary `moq-lite-07` shim) owns mesh gossip routing (and custom non-gossip routers may still cluster over plain `moq-lite-08-wip` links).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`): ✅ drop `moq-cluster` once `kixel-00-wip` replaces the IETF mesh gossip wire, making `moq-transport` edge-only and removing the second hop-chain routing wire (rejected: keeping `moq-cluster` for `openmoq/moqx` and `openmoq/moq5` relay interop). This is wire work for `0.23` in `m3` (gated on `version.json` `phase = "wire"` after the `0.22.0` post-cut re-split).

Steps:
- Delete `rs/moq-net/src/ietf/cluster.rs`, its setup/namespace/publish-namespace hooks, and any `moq-cluster`-only routing code in `rs/moq-net/src/ietf/` and `rs/moq-net/src/model/origin.rs`.
- Delete the corresponding `moq-cluster` setup/advert logic in `js/net/src/ietf/`.
- Enforce `moq-transport` as edge-only in relay cluster configuration and forwarding (refuse `moq-transport` on cluster peer dials and prevent `moq-transport` sessions from forming relay-to-relay announcement loops without `HOP_PATH`).
- Delete `drafts/draft-lcurley-moq-cluster.md` and remove references from `doc/` and interop suites, while keeping the four allocated code-point rows (`0x40B54`, `0x40B56`, `0x40B57`, `0x40B58`) in `drafts/README.md` marked `retired, do not reuse` so later extensions never collide with third-party relays still sending them.
- Confirm `draft-ietf-moq-transport` draft-23 `NAMESPACE` empty parameter block decoding still conforms to Section 9.15 without `moq-cluster`.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: removes any `moq-cluster`-specific options if exposed. Wire: removes `HOP_ID` (`0x40B54`), `RELAY_COST` (`0x40B56`), `HOP_PATH` (`0x40B57`), and `ROUTE_COST` (`0x40B58`) negotiation on `moq-transport` (wire phase).

## Required

- [MoQ over kixel-00-wip](/quest/m3/kixel-net/moq-service.md) - replaces the IETF gossip wire with `kixel-00-wip` mesh routing before removing `moq-cluster`

## Related

- [Range FETCH](/quest/0.22.x/ietf-range-fetch.md) - `moq-transport` upstream range `FETCH` proxying remains for edge-to-relay links once relay-to-relay `moq-transport` clustering is removed
