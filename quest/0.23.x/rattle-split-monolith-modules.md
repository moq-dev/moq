# [M] Split oversized Rattle .rt monoliths into focused modules

## Goal

Decompose the 1,000+ LOC `.rt` files accumulated during Wave 1–3 of the Rattle `moq-net` redesign into focused, cohesive submodules (targeting <=~600–800 LOC per file) with zero behavioral, API, wire, or proof regression.

Non-goals:
- Changing protocol semantics, wire formats, or public Rattle crate APIs.
- Splitting or delaying [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (this cleanup runs post-cutover in `0.23.x`).
- Introducing arbitrary hard line-count lints in `snek` or `sh/` (split along natural responsibility seams).

## Plan

Decided 2026-12-30 (maintainer, 24h PR audit `/quest-plan`):
- ✅ Keep [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) atomic and add a post-cutover `0.23.x` quest to split the 1k–3k LOC `.rt` monoliths (rejected: splitting `cutover-rs.md` into 2 staged PRs; leaving the monoliths unsplit).

Updated 2027-01-01 (maintainer, 24h PR audit `/quest-plan`):
- ✅ Include the newly landed `rattle/moq_host` monoliths (`track.rt` at 3,561 LOC, `session.rt` at 1,698 LOC, `cast.rt` at 1,305 LOC, `list.rt` at 1,008 LOC, `eight.rt` at 912 LOC, and evaluating moving `object.rt` at 794 LOC into `moq_wire_ietf`) alongside the Wave 1–3 monoliths below.

### Target files (2027-01-01 baseline on `main`)

Production crates (highest priority):
- `rattle/moq_host/src/track.rt` (**3,561 LOC**, single 2,339-LOC `impl Parts`): split local publisher/`FetchHandler`/`Viewer`, ranged `moq-lite-01..07` serving, `moq-lite-08` serving, IETF `Object` serving, and `Monitor`/failover/governor coordination into focused submodules.
- `rattle/moq_host/src/session.rt` (**1,698 LOC**): separate ranged `moq-lite-01..07` (`hear`/`Taking`/`about`) from direct `moq-lite-08`/`kixel-00`/`moq-transport` (`noticed`/`Lend`/`concerns`) dispatch and shared session lifecycle.
- `rattle/moq_host/src/cast.rt` (**1,305 LOC**) and `rattle/moq_host/src/list.rt` (**1,008 LOC**): extract shared slot/routing/errand helpers and separate publisher vs subscriber sides.
- `rattle/moq_host/src/eight.rt` (**912 LOC**) and `rattle/moq_host/src/object.rt` (**794 LOC**): split `eight.rt` by request/session role, and evaluate moving `object.rt`'s `moq-transport` server orchestrator into `rattle/moq_wire_ietf` (or onto `TrackReader`) so `moq_host` stays thin glue.
- `rattle/moq_lite08/src/serve.rt` (**2,478 LOC**): split into cohesive concerns (e.g. live serving, cache/pull serving, retraction/drops, bounded accounting/credit helpers; see also [moq-lite08-serve-via-track-reader.md](/quest/0.23.x/moq-lite08-serve-via-track-reader.md)).
- `rattle/moq_wire_lite06/src/peer.rt` (**1,892 LOC**) and `rattle/moq_wire_lite07/src/peer.rt` (**1,373 LOC**): split by session role/phase (handshake/setup, announcements/tracks, subscriptions/data).
- `rattle/track_reader/src/past.rt` (**1,579 LOC**): separate unordered streaming pull, ordered IETF fetch serving, `Start::Time`/`LiveBack` resolution, and `Mode::Info` locate helpers.
- `rattle/moq_wire_lite/src/serve.rt` (**1,551 LOC**): separate feed/range serving from drop/skip replay and `Part::salvage` helpers (and evaluate consolidating onto `TrackReader`).
- `rattle/moq_lite08/src/session.rt` (**1,464 LOC**): separate session lifecycle/control routing from subscription/pull state transitions.
- `rattle/track_bridge/src/line.rt` (**1,180 LOC**): separate live open-group tracking from failover/drop retraction.
- `rattle/fetch_coalesce/src/inflight.rt` (**1,060 LOC**): separate window/backpressure/eviction accounting from fan-out/reconnect delivery.
- `rattle/moq_wire_ietf/src/pull.rt` (**1,087 LOC**): separate fetch/subgroup state from stream framing.

Out of scope here: `rattle/kixel_node/src/{node,outbox}.rt` (1,329 / 1,001 LOC) are left for [route-node-proofs.md](/quest/0.23.x/route-node-proofs.md) to split along its proof seams so `kixel_node` paths and `ported.txt` stay aligned with the planned `Outbox` refinement contracts.

Test-harness crates (split where clearly overgrown while keeping scripts readable):
- `rattle/lite07_cases/src/world.rt` (**2,983 LOC**), `rattle/ietf_cases/src/node.rt` (**1,721 LOC**), `rattle/bridge_cases/src/world.rt` (**1,503 LOC**), `rattle/route_cases/src/world.rt` (**1,470 LOC**), `rattle/route_cases/src/exclusions.rt` (**1,107 LOC**).

### Execution rules

- Preserve `#![never_panics]`, `#![total]`, acyclic crate layering (`rattle/AGENTS.md`), and all existing `specs/` and `proofs/` without weakening any invariant.
- Keep splits pure-refactor: no semantic changes, no test deletions.
- After splitting, refresh MIR and proofs (`snek prove --write`, `snek upload` with `SNEK_R2_*` from `bws` for affected packaged crates) and verify `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, `just rattle-rust miri`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) - produced the Wave 1–3 Rattle crates this refactors
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands first in `0.23`
- [Prove RouteNode advertise == forward and waiter wakeups](/quest/0.23.x/route-node-proofs.md) - owns `rattle/kixel_node/src/{node,outbox}.rt` proof seams

## Hosts

- linux - `snek prove --check`, `snek upload --check`, and `just rattle-rust miri` run on Linux
- x86_64
- aarch64
