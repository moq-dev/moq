# [M] Remove moq-cluster from moq-net, @moq/net, and drafts

## Goal

`draft-lcurley-moq-cluster` (`HOP_ID`, `RELAY_COST`, `HOP_PATH`, `ROUTE_COST` over IETF `moq-transport`) is removed from `rs/moq-net`, `js/net`, tests, docs, and `drafts/`, leaving IETF `moq-transport` strictly as a single-route edge compatibility layer while Kixel (`kixel-01-wip`, plus the temporary `moq-lite-07` shim) owns all relay-to-relay clustering.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`): ✅ drop `moq-cluster` once MoQ runs over `kixel-01-wip`, making `moq-transport` edge-only and removing the second hop-chain routing wire (rejected: keeping `moq-cluster` for `openmoq/moqx` and `openmoq/moq5` relay interop). This is wire work for `0.23` in `m3` (gated on `version.json` `phase = "wire"` after the `0.22.0` post-cut re-split).

Steps:
- Delete `rs/moq-net/src/ietf/cluster.rs`, its setup/namespace/publish-namespace hooks, and any `moq-cluster`-only routing code in `rs/moq-net/src/ietf/` and `rs/moq-net/src/model/origin.rs`.
- Delete the corresponding `moq-cluster` setup/advert logic in `js/net/src/ietf/`.
- Delete `drafts/draft-lcurley-moq-cluster.md` and remove references from `drafts/`, `doc/`, and interop suites.
- Confirm `draft-ietf-moq-transport` draft-23 `NAMESPACE` empty parameter block decoding still conforms to Section 9.15 without `moq-cluster`.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: removes any `moq-cluster`-specific options if exposed. Wire: removes `HOP_ID` (`0x40B54`), `RELAY_COST` (`0x40B56`), `HOP_PATH` (`0x40B57`), and `ROUTE_COST` (`0x40B58`) negotiation on `moq-transport` (wire phase).

## Required

- [MoQ over kixel-01-wip](/quest/m3/kixel-net/moq-service.md) - ensures Kixel carries all relay-to-relay MoQ traffic before removing `moq-cluster`
