# [L] Add push-initiated MoQ PUBLISH with LISTEN routing and moq-transport SUBSCRIBE_TRACKS

## Goal

`drafts/draft-lcurley-moq-lite.md`, `drafts/draft-lcurley-kixel.md`, `rs/kixel-net`, `rs/moq-net`, and `js/net` (`@moq/net`) support push-initiated MoQ track publishing (`LISTEN(prefix)` + `PUBLISH(broadcast, track)`) with full multi-hop fan-out to every matching listener across `moq-lite-08-wip`, `kixel-00-wip`, and `moq-transport` (`SUBSCRIBE_TRACKS` `0x51` + `PUBLISH` `0x1D`) without gossiping per-producer `ANNOUNCE` routes for ephemeral producers. This unlocks high-cardinality N-to-M push workloads (such as client QoE telemetry, event beacons, and push ingest from many short-lived clients to standing collectors) while keeping relay-side `moq-stats` on pull `ANNOUNCE`/`SUBSCRIBE` and keeping 1:1 non-fanout tunnels on `kixel-net` `DIAL`/`ACCEPT`.

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan`):
- ✅ Add `LISTEN(prefix)` (signaling which connections want pushed tracks under `prefix`, the `moq-lite` counterpart to `moq-transport` `SUBSCRIBE_TRACKS`) + `PUBLISH(broadcast, track)` as a full-mesh push fan-out primitive across `moq-lite-08-wip`, `kixel-00-wip`, and `moq-transport`, routing `PUBLISH` to **all** matching listeners without gossiping `ANNOUNCE` for pushed broadcasts (rejected: edge-only `Origin` bridging without relay-to-relay push-interest routing; forcing push telemetry onto 1:1 `kixel-net` `DIAL`, which prevents multi-consumer fan-out; dropping `PUBLISH` planning).
- ✅ Reuse existing `publish` (sender) and `subscribe` (listener) prefix grants with zero new grant verbs, keeping `dial`/`accept` exclusively for 1:1 `kixel-net` tunnels.
- ✅ Reuse `moq-lite`'s existing priority model (`Subscriber Priority` > `Publisher Priority`, `TOO_FAR_BEHIND` preemption): `LISTEN(prefix)` carries default `Subscriber Priority`, `Group Order`, `Max Age`, and `Forward`/`Paused` preferences; `PUBLISH` carries immutable `Publisher Priority`/`Publisher Max Age`/`Timescale` inline; `PUBLISH_OK` and live updates on the open `PUBLISH` bidi stream override per-track priority/order/max-age/pause, and relays fold downstream listener preferences upward via `max(Subscriber Priority)` and widest `Max Age` so untrusted push producers cannot starve higher-priority traffic.

Steps:
- Specify `LISTEN(prefix)` and `PUBLISH(broadcast, track)` in `drafts/draft-lcurley-moq-lite.md` (`moq-lite-08-wip`) and push-interest Route Stream propagation in `drafts/draft-lcurley-kixel.md` (`kixel-00-wip`):
  - `LISTEN(prefix)` declares subscriber interest in pushed tracks beneath `prefix` along with default `Subscriber Priority`, `Group Order`, `Max Age`, and `Forward`/`Paused` flag, bounded per session (matching `announce-watches.md` watch bounds).
  - `PUBLISH(broadcast, track, identity, publisher_priority, publisher_max_age, timescale, ...)` opens a bidi control stream answered by `PUBLISH_OK` (per-track `Subscriber Priority`, `Group Order`, `Max Age`, pause/resume) or refusal (`UNAUTHORIZED`, `UNINTERESTED`, `NOT_SUPPORTED`), optionally pushing optimistic first-flight `GROUP` / `DATAGRAM` streams when `Forward = 1`, and accepting live priority/order/max-age/pause updates on the open `PUBLISH` bidi stream.
  - On `kixel-00-wip`, relays propagate `LISTEN(prefix)` push-interest across the Route Stream (keyed by a dedicated MoQ push-interest `Service`, loop-free and `subscribe`-grant scoped) so every relay knows which neighbor links have downstream listeners matching a pushed path with O(listeners) route state and zero per-producer `ANNOUNCE` gossip.
- Implement `LISTEN` + `PUBLISH` in `rs/kixel-net` (push-interest route propagation), `rs/moq-net` (both `moq-lite-08-wip` and `kixel-00-wip` MoQ service), and `js/net` (`@moq/net`) in the same PR (Cross-Package Sync):
  - Authorize `PUBLISH` senders against `publish` grants and `LISTEN` receivers against `subscribe` grants (narrowing/revocation tears down affected `LISTEN` watches and active pushed tracks).
  - Fan out each incoming `PUBLISH` hop-by-hop to **every** matching authorized downstream listener (independent downstream `Subscriber Priority`/`Group Order`/`Max Age` scheduling, folding `max(Subscriber Priority)` and widest `Max Age` upward on `PUBLISH_OK`/updates) while also serving local `Origin` subscribers when present. Preserve refusal of unsolicited `PUBLISH` offers (`Offer::Unsolicited` in `rs/moq-net/src/ietf/subscriber/tracks.rs` and `js/net/src/ietf/subscriber.ts`) when no authorized `LISTEN` or listing demand matches, and retain the existing paused listing path.
- Bridge `moq-transport` `SUBSCRIBE_TRACKS` (`0x51`, replacing the current incoming refusal in `rs/moq-net/src/ietf/publisher.rs`) and `PUBLISH` (`0x1D`, using the existing version-aware `PUBLISH_OK` / `REQUEST_OK` / `REQUEST_ERROR` codecs in `rs/moq-net/src/ietf/subscriber/tracks.rs` and `rs/moq-net/src/ietf/request.rs`) onto the same `LISTEN`/`PUBLISH` machinery at edge sessions (keeping `moq-transport` edge-only while `kixel-00-wip` carries multi-hop `LISTEN` routing).
- Add unit, multi-hop integration, Rust<->JS interop, and priority/anti-starvation tests covering:
  - 100+ ephemeral producers pushing `PUBLISH` across 2+ relays to multiple standing `LISTEN` collectors simultaneously (verifying multi-consumer fan-out, zero `ANNOUNCE` route churn, and independent downstream priorities with upstream `max()` folding).
  - Untrusted producer stamping `Publisher Priority = 255` preempted cleanly by a lower `Subscriber Priority` set on `LISTEN`/`PUBLISH_OK`.
  - `moq-transport` `SUBSCRIBE_TRACKS` client receiving pushed tracks from a `moq-lite-08-wip` producer across a `kixel-00-wip` relay hop (and vice versa), plus negative `publish`/`subscribe` grant tests.
  - Fan-out benchmark swept over producer count and listener count under bufferbloat.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `moq-net` and `@moq/net` `listen`/`publish` push-track APIs (plus additive `kixel-net` push-interest service routing). Wire: `LISTEN` + `PUBLISH` / `PUBLISH_OK` on `moq-lite-08-wip`, push-interest routing on `kixel-00-wip`, and incoming `SUBSCRIBE_TRACKS` (`0x51`) support on `moq-transport`.

## Required

- [Add moq-lite-08-wip and enable kixel-00-wip by default](/quest/0.23/kixel-net/lite-08-and-defaults.md) - provides `moq-lite-08-wip` edge framing and default `kixel-00-wip` relay mesh links

## Related

- [Open independent lite-08 watches on shared announcement streams](/quest/0.23/announce-watches.md) - sibling `moq-lite-08-wip` edge watch framing (`LISTEN` follows the same bounded watch principles)
- [Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay](/quest/0.22.x/kixel-net/unicast-stream.md) - explicit 1:1 non-fanout tunnel primitive (`dial`/`accept`), contrasted with MoQ push fan-out here
