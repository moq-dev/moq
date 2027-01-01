# [M] Retire redundant TrackBridge secondary line after route convergence

## Goal

Retire `TrackBridge`'s `Which::Secondary` line once `Which::Primary` would serve every secondary peer under `place()` and covers the live stream, by emitting `Action::Detach` for converged secondary peers and wiring a lossless re-subscribe (`Start::Position`) or host re-attach path onto `Primary` without losing groups, and tighten `a_ring_goes_on_without_a_link` in `rattle/moq_host/tests/rings.rs` to allow at most one copy per link after convergence.

Non-goals: building a custom `MoveToPrimary` reader-migration state machine inside `TrackBridge`, altering `RouteNode` routing rules, or gating `0.23.0` [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (correctness is unaffected).

## Plan

Decided 2026-12-31 (maintainer, `/quest-import` [#15120](https://github.com/moq-dev/moq/issues/15120)): ✅ retire redundant `Which::Secondary` lines via `Action::Detach` + `Start::Position` failover in `0.23.x` after [moq-host-protocols.md](/quest/0.23/moq-net-redesign/moq-host-protocols.md) (rejected: custom `MoveToPrimary` reader-migration state machine inside `TrackBridge`; accepting persistent 2x post-failover link bandwidth).

### Mechanism & catches

- `TrackBridge::follow()` (`rattle/track_bridge/src/bridge.rt:45-52, 118-144, 154-195, 228-243, 346-361`) currently only emits `Action::Detach { peer }` when `line.asks(*peer)` and never retires `secondary` once `primary` reroutes onto the same upstream.
- **No premature detach/cancel:** Do NOT detach secondary peers or cancel `secondary` until `primary` is answered (`primary.live_key().is_some()`), covers `secondary`'s live edge, and stops asking any `Secondary` peer; otherwise a failed or lagging reroute will drop an active open group.
- **No detach/re-attach reset loop (`place()` parity):** Checking only `!self.primary.asks(peer)` is insufficient in rings where `Primary` asks `X` and `X`'s path leads back through `peer`: `TrackBridge::place()` (`rattle/track_bridge/src/bridge.rt:130-134`) also requires `own == answer || answer == Answer::Waiting`. Pass `routes: &mut RouteNode` into `follow()` (every caller in `bridge.rt` already has `routes`) and detach a secondary peer only when `place()` would now select `Which::Primary` for it; otherwise `peer` would be placed back on `Secondary` and detached in a loop.
- **Lossless detach handoff in `moq_host` (not covered by today's `strand`):** Today `Action::Detach { peer }` in `rattle/moq_host/src/track.rt:1014-1020` always calls `self.strand(at)` (`track.rt:882-889`), closing the peer's subscription with `Refusal::Unroutable`. When a detached downstream relay's only source is this node (e.g. over `moq-lite-01..07`), downstream receives `Event::Lost`, calls `lost(..., is_closed: false)` (`track.rt:701-703`) -> `bridge.failed()` (`track.rt:629-632`) -> `Line::fail()` (`rattle/track_bridge/src/line.rt:957-964`), ending every open group as `Incomplete` and failing the track with `Status::Failed`. Today's `Action::Detach` only targets loop peers, so retiring a healthy secondary peer requires an explicit lossless handoff step in `moq_host` (either a retryable detach/re-subscribe signal handled by downstream via `Start::Position` without calling `Line::fail()` or poisoning `routes.refused(peer)`, or detaching and re-attaching the peer's `Serve` reader onto `Primary` inside `moq_host` when `place()` now returns `Primary`, while keeping `strand(Unroutable)` for actual loop peers).

### Steps

1. Pass `routes: &mut RouteNode` into `TrackBridge::follow()` (`rattle/track_bridge/src/bridge.rt`) and emit `Action::Detach { peer }` for each `Secondary` peer only once `primary.live_key().is_some()`, `primary` covers `secondary`'s live edge, and `place()` would select `Which::Primary` for `peer` (`!self.primary.asks(peer) && (own == answer || answer == Answer::Waiting)`).
2. Update `rattle/track_bridge/specs/Lib.antt` (`PlacedAway` and any accompanying invariants) so all MIR proofs pass without weakening safety guarantees.
3. Update `rattle/moq_host/src/track.rt` to wire the lossless handoff when `Action::Detach` targets a converged secondary peer (so a downstream relay whose sole source is this node transitions onto `Primary` via `Start::Position` or local re-attach without triggering `Line::fail()` or dropping open groups, across `moq-lite-01..07`, `moq-lite-08`, `kixel-00`, and `moq-transport`), and verify `TrackBridge::detach()` closes `secondary` once its last reader leaves.
4. Add unit and negative-control tests in `rattle/bridge_cases` and `rattle/moq_host` verifying:
   - No premature detach while `primary` is unanswered, lagging behind `secondary`'s live edge, or still asking a secondary peer.
   - Ring negative control: when `primary` asks `X` whose path loops back through secondary peer `P` (`own != answer`), `follow()` does NOT detach `P` (preventing a detach/re-attach reset loop).
   - Single-upstream negative control: when detached relay `B`'s only source for a live open group is relay `A`'s `Secondary`, converging `A`'s `Primary` retires `Secondary` with zero dropped groups or frames and no `Status::Failed` on `B`.
5. Tighten `rattle/moq_host/tests/rings.rs:141-173` (`a_ring_goes_on_without_a_link`, currently `*count <= 2` on `ring.carried(3..6)`) to `*count <= 1` post-convergence.

### Verification

- `cargo nextest run --manifest-path rattle/moq_host/Cargo.toml --test rings a_ring_goes_on_without_a_link`
- `cargo nextest run --manifest-path rattle/bridge_cases/Cargo.toml`
- `snek prove --write track_bridge bridge_cases moq_host && snek upload --check`
- `just rattle && just rattle-rust`

Public API: none. Wire: none.

## Role

- advice - Rattle core state machine and MIR proof maintenance

## Required

- [Add moq-lite-08, kixel-00, and moq-transport sessions to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-protocols.md) - introduces `rattle/moq_host/tests/rings.rs`

## Closes

- [#15120](https://github.com/moq-dev/moq/issues/15120)

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
