# [L] Settle warm-pull routing rules in kla::live and retire WarmSettle.tla

## Goal

Once the maintainer approves building cache-aware warm pulls on `kixel-00-wip`, resolve all five verified structural gaps in the ranked-reader warm-pull design, prove loop freedom, eventual feeding (`EventuallyFed`), settling (`PullsQuiet`), and bounded flap under directed asymmetric link costs, independent stream delivery, and mixed unranked relays in `kla::live`, and retire `rs/moq-net/verify/warm/` (`WarmSettle.tla`) and `.agents/skills/verify-warm/`. If the maintainer instead chooses to drop cache-aware warm pulls, delete this epic and retire `rs/moq-net/verify/warm/` + `.agents/skills/verify-warm/` in the dropping PR.

## Plan

Split from the 562-line `quest/m3/cache-routing/select.md` (historical 2026-11 benchmark tables stay in git history).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ keep gated on the maintainer's latency-cost decision below; if approved, resolve all five verified structural objections against `rs/moq-net/src/route/relay.rs` and `WarmSettle.tla` in a `kla::live` proof before wiring `kixel-00-wip` in [warm-kixel-impl](/quest/m3/cache-routing/warm-kixel-impl.md) (rejected: keeping all 4 workstreams bundled in one `[XL]` `select.md`).

All five structural gaps verified against `rs/moq-net/src/route/relay.rs` and `WarmSettle.tla` that must be settled and proved here before [warm-kixel-impl](/quest/m3/cache-routing/warm-kixel-impl.md) starts:
1. **Per-broadcast warmth vs per-track `SUBSCRIBE`:** `Front` subscribes per `track::Key` (including metadata-only `Key { meta: true }`). Exclude metadata-only and catalog tracks from warmth at minimum, and measure per-track vs per-broadcast warmth in `warmth.rs` before freezing wire adverts so an audio-only or catalog-only reader never steers an 8 Mbps video pull onto an extra hop.
2. **Split horizon hiding N's route cost:** `Offer::onward` (`rs/moq-net/src/route/relay.rs:182-188`) suppresses routes whenever `to.relay` appears *anywhere* on N's path (not just direct next-hop), whereas `WarmSettle.tla` cheated via a global oracle `route[c][2]`. Replace `Useful(R, N)`'s reliance on N's hidden route cost (for example advertise when `O(R->N) < R's route cost` whenever N hides its route).
3. **Asymmetric link costs:** `Port::cost` (`rs/moq-net/src/route/relay.rs:206-219`) is configured per side independently, while `WarmSettle.tla` keyed `Prices` by unordered `Pair(a, b)`. Either exchange each side's link cost on `SETUP` or enforce symmetric warm-link pricing, and model directed asymmetric link costs in `kla::live`.
4. **`draining` and `priority` in warm rank:** Cold ranking (`relay.rs:225-236`) orders by `(draining, Reverse(priority), cost)`. Promote warm rank to `(draining, Reverse(priority), cost, Node ID)` and option order to `(draining, Reverse(priority), cost)` so a `GOAWAY`-draining peer or lower-priority warm link never outranks a healthy or higher-priority cold route.
5. **Claimant Node ID pinning and `(Path, Identity)` keying on `kixel-00-wip`:** Broadcast `Identity` is scoped to a broadcast `Path` (two paths served by the same claim can reuse an identity and track name for different content). Define explicitly that shared copies and warm offers key by `(Path, Identity)` (and include `track::Key` for track-specific pulls), riding [track failover](/quest/m3/route-health/failover.md)'s shared copy layer rather than per-claimant pinning or identity-only keying.

Scope (once the Waiting gate approves building):
- Settle and document the five rules above in `rs/kixel-net/src/route/` (or `rs/moq-net/src/route/`) and verify them with `kla::live` covering directed asymmetric costs, independent stream delivery, mixed unranked relays, and bounded `Flap` (`EventuallyFed`, `PullsQuiet`, loop freedom).
- Delete `rs/moq-net/verify/warm/` (`WarmSettle.tla`) and `.agents/skills/verify-warm/`, and remove the Nightly `WarmSettle` TLA+ leg.

Public API: none. Wire: none (model and spec proof before [warm-kixel-impl](/quest/m3/cache-routing/warm-kixel-impl.md)).

## Waiting

- Maintainer: once the deployment routes by latency link costs, decide whether to accept the warm discount's trade and build the port on `kixel-00-wip` (measured under latency costs: 20% fewer backbone link-groups at +7 to 21% mean reader latency with warm price at a third of cold, and 2% without one), or drop the epic (if dropped, retire `rs/moq-net/verify/warm/` and `.agents/skills/verify-warm/` in the dropping PR). Done when recorded in this Plan.

## Related

- [Warm-pull kixel-00-wip implementation](/quest/m3/cache-routing/warm-kixel-impl.md) - implements the `kixel-00-wip` wire, production selection, and sweeps proved here
- [Retire Handover.tla with kla::live](/quest/m3/formal-invariants/retire-handover-tla.md) - sibling `kla::live` retirement quest
