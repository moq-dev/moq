# [M] Bridge standard IETF moq-transport PUBLISH and SUBSCRIBE_TRACKS(FORWARD = 1) onto N:1 push

## Goal

Bridge standard IETF `moq-transport` edge sessions (`SUBSCRIBE_TRACKS(FORWARD = 1)` `0x51` + `PUBLISH` `0x1D`, with zero custom IETF extension and zero new public API per `AGENTS.md`) onto the unified Rust/JS session `listen(prefix)` / `publish(broadcast, track)` API and isolated `Service::MoqPush` N:1 anycast relay plane from [moq-publish.md](/quest/0.23/moq-publish.md), leaving `SUBSCRIBE_TRACKS(FORWARD = 0)` on the existing pull track-listing path.

Non-goals: adding any IETF-only public API (`AGENTS.md`), writing a custom IETF `SUBSCRIBE_TRACK` extension draft, or bridging pushed tracks into pull `Origin` caches.

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of [moq-publish.md](/quest/0.23/moq-publish.md) following the 2026-12-26 per-wire split precedent (`js-kixel-push.md`) so [feedback-publish.md](/quest/0.23/feedback-publish.md) and this IETF `moq-transport` bridge run in parallel once `moq-lite-08-wip` and the unified session API land.

Settled maintainer decisions carried from [moq-publish.md](/quest/0.23/moq-publish.md) (2026-12-24 / 2026-12-25):
- ✅ Bridge prefix-only `LISTEN(prefix)` onto standard IETF forwarding `SUBSCRIBE_TRACKS(FORWARD = 1)` (`0x51`) on both client and relay while preserving `SUBSCRIBE_TRACKS(FORWARD = 0)` for the shipped pull track-listing path, with no custom IETF extension.
- ✅ Route incoming IETF `PUBLISH` N:1 anycast to one winning listener (across `kixel-00-wip`, `moq-lite-08-wip`, and IETF `SUBSCRIBE_TRACKS(FORWARD = 1)` listeners) with complete isolation from pull `Origin` caches.

Steps (Rust `rs/moq-net` + JS `js/net` together per Cross-Package Sync):
- Keep `SUBSCRIBE_TRACKS(FORWARD = 0)` (`0x51`) exclusively on the shipped pull track-listing path: outgoing pull `TRACKS` discovery continues sending `SUBSCRIBE_TRACKS(FORWARD = 0)` and holding answering paused `PUBLISH`es for pull `Origin`, and incoming `SUBSCRIBE_TRACKS(FORWARD = 0)` on our relay stays refused with `NOT_SUPPORTED`.
- Map forwarding `SUBSCRIBE_TRACKS(FORWARD = 1)` (`0x51`) <-> `LISTEN(prefix)` and forwarding `PUBLISH` (`0x1D`) <-> `PUBLISH(broadcast, track)` at IETF edge sessions (unsolicited `PUBLISH` with no matching `LISTEN` or listing stays refused). Respect per-draft `PUBLISH_OK` and `REQUEST_UPDATE` rules:
  - On draft-18, carry `FORWARD = 1`, `SUBSCRIBER_PRIORITY`, and `GROUP_ORDER` directly on `PUBLISH_OK`.
  - On draft-20+, where `PUBLISH_OK` carries an empty parameter block and `REQUEST_UPDATE` carries `SUBSCRIBER_PRIORITY` (`0x20`) and `FORWARD = 1` / `PAUSED = 0` (`0x10`/`0x11`) but never `GROUP_ORDER` (`0x22`), answer with empty `PUBLISH_OK` and follow with `REQUEST_UPDATE` carrying `SUBSCRIBER_PRIORITY` and `FORWARD = 1` / `PAUSED = 0` whenever listener settings differ from `PUBLISH` defaults (and on subsequent live priority retunes).
  - On IETF hops, `GROUP_ORDER` is fixed when the subscription is established (`PUBLISH_OK` on draft-18, the `PUBLISH` value on draft-20+); any differing or retuned listener `Group Order` (like `Max Delay`, which has no IETF parameter distinct from the dropped `DELIVERY_TIMEOUT`) is applied locally on our outgoing relay/edge hop rather than sending an illegal `0x22` or custom IETF parameter.
- Enforce disjoint prefixes between pull listings (`FORWARD = 0`) and push listeners (`FORWARD = 1`) on the same IETF session (refusing a local `listen(prefix)` or pull listing that overlaps the other on that session, and using draft-23 `SUBSCRIBE_TRACKS_ID` `0x36` when present to verify ownership), so pull and push tracks never share one `SUBSCRIBE_TRACKS` request or collide.
- Because IETF `moq-transport` carries no `LISTEN` claim notifications back to publishers, an IETF publisher offers `PUBLISH` directly when requested by the application (handling `REQUEST_ERROR` refusal instead of waiting for a covering `LISTEN` claim).
- Update `doc/concept/standard.md` and `rs/moq-net/INTEROP.md` to document the `SUBSCRIBE_TRACKS` `FORWARD = 0` pull-listing vs `FORWARD = 1` push-listener split.
- Add standard IETF `moq-transport` interop tests (`PUBLISH` + `SUBSCRIBE_TRACKS(FORWARD = 1)`) across both `moq-net -> our relay -> kixel-00-wip` and `moq-net -> IETF relay -> moq-net`, verifying `SUBSCRIBE_TRACKS(FORWARD = 0)` remains on the pull listing path (refused incoming on our relay) and overlapping pull/push prefixes on one IETF session are rejected cleanly.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: none (plugs into the unified `listen(prefix)` / `publish(broadcast, track)` API from [moq-publish.md](/quest/0.23/moq-publish.md); no IETF-only public API). Wire: standard IETF `PUBLISH` (`0x1D`) + `SUBSCRIBE_TRACKS(FORWARD = 1)` (`0x51`).

## Required

- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and unified Rust/JS session APIs](/quest/0.23/moq-publish.md) - establishes the unified Rust/JS session `listen`/`publish` API and relay N:1 anycast push router that this IETF adapter plugs into

## Related

- [Replace .echo broadcasts with feedback over LISTEN/PUBLISH](/quest/0.23/feedback-publish.md) - runs in parallel once `moq-publish.md` lands
