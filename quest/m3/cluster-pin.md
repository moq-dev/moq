# [M] Carry a consumer pin to the relay that origin-serves the broadcast

## Goal

A pin taken on any relay in a cluster protects the pinned groups on the relay that origin-serves the broadcast, under the same retention bound as a local pin, so a peer can refetch them while the origin holds the pin. A stateless HTTP front (such as `moq-hls` behind GeoDNS) that lists a segment only once the origin confirmed its pin never 404s, within that pin's retention bound, when another relay fetches the segment's groups over the cluster from an origin under pressure.

## Plan

Decided 2026-12-04 (maintainer, [review of moq-dev/moq#10391](https://github.com/moq-dev/moq/pull/10391#issuecomment-7405601197)): ✅ split the cross-relay pin out of [relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md), which ships pins and floors on the relay that took the pin, into this wire quest, which owns [#10371](https://github.com/moq-dev/moq/issues/10371) (rejected: making that quest depend on this one landing first).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ target MoQ-over-`kixel-00-wip` (per the 2026-12-06 `kixel-net` decision that relay clusters run `kixel-00-wip` and `moq-lite-08-wip` is edge-only), use a dedicated bidirectional `PIN` stream restricted to routing (`Node ID`) peers instead of a `SUBSCRIBE` parameter, keep intermediate hops forward-only without double-charging `cache.pins`, and add async origin-confirmation and loss reporting on `cache::Pin` (rejected: putting `PIN` on `moq-lite-08-wip`; using a `SUBSCRIBE` parameter carrier which lacks 1:1 ack on `SUBSCRIBE_UPDATE`, hits the 65 KB fan-in cap, and couples pin lifetime to subscriptions; Drop).

Steps:
- Specify the MoQ-over-`kixel-00-wip` bidirectional `PIN` stream (`PIN(broadcast, identity, node, track, range)` -> `PIN_OK` / stream reset on refusal; FIN or stream/session close releases the pin) in `drafts/draft-lcurley-kixel.md` (or the MoQ-on-Kixel service spec) and implement it in Rust (`moq-wire`/`kixel-wire`; the JS client runs no cluster), hidden behind `moq-net`'s API so `moq-relay` never branches on protocol version.
- **Trust & multi-hop rules:**
  - Accept `PIN` streams only on routing cluster sessions that negotiated a `Node ID`; reject `PIN` from non-routing edge sessions with a stream/protocol error so untrusted subscribers cannot exhaust `cache.pins`.
  - Route `PIN` toward `node` (the origin-serving relay); intermediate relays forward the `PIN` stream without double-charging their own `cache.pins` budget, and never forward past the origin-serving relay.
  - On the origin-serving relay, hold the peer's pin with a local `cache::Pin` under the same retention bound and relay-wide `cache.pins` budget, bounded per peer session as peer-controlled input.
- **Async confirmation & disconnect API on `cache::Pin`:** Extend `cache::Pin` (from [relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md) / [moq-dev/moq#11018](https://github.com/moq-dev/moq/pull/11018)) with an async confirmation/status surface (for example `poll_confirmed` / `confirmed()` and disconnect/loss observation) so a caller knows when origin protection holds and learns if the cluster session to the origin drops instead of silently assuming retention.
- Mixed versions: toward a relay on `0.22` (`moq-lite-07`), no `PIN` stream is opened and a pin protects only the relay that took it, reporting local-only/unconfirmed to callers that require cross-relay confirmation.
- Test across two and three relays (`Edge -> Mid -> Origin`) under pressure, verifying `Mid` does not double-charge `cache.pins`, an edge subscriber cannot open `PIN`, origin confirmation resolves before listing, session drop reports pin loss, and a subscriber on another relay fetches pinned groups after caches evict everything evictable. Run `just test interop --all`.

Public API: additive async origin-confirmation and loss reporting on `cache::Pin` in `moq-net`. Wire: dedicated bidirectional `PIN` stream in the MoQ service on `kixel-00-wip` (wire phase).

## Waiting

- Maintainer: open `version.json` `phase = "wire"` (verify `version.json` reports `"phase": "wire"`).

## Required

- [Relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md) - the local `cache::Pin` handle, pin budget, and floor this extends
- [MoQ service on kixel-00-wip](/quest/m3/kixel-net/moq-service.md) - provides the `kixel-00-wip` MoQ service framing and routing peer sessions

## Closes

- [#10371](https://github.com/moq-dev/moq/issues/10371)
