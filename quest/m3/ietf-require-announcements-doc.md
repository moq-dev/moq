# [XS] Document that moq-dev readers require broadcast announcements on the Standards page

## Goal

Document on the Standards documentation page that `moq-dev` readers subscribe only to announced broadcasts (`PUBLISH_NAMESPACE` or `SUBSCRIBE_NAMESPACE`) and do not fall back to unannounced `SUBSCRIBE` when a `moq-transport` publisher refuses `SUBSCRIBE_NAMESPACE`.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10674](https://github.com/moq-dev/moq/issues/10674)): ✅ keep requiring announcements and document this requirement on the Standards page so other `moq-transport` implementations (such as MediaMTX) know what `moq-dev` expects (rejected: falling back to direct `SUBSCRIBE` when `--broadcast` is named and `SUBSCRIBE_NAMESPACE` returns `NOT_SUPPORTED`).

Decided 2026-12-06 (maintainer, `/quest-plan` on [single-session moq-net](/quest/m3/kixel-net/single-session.md)) and amended 2026-12-07 (maintainer, `/quest-plan`): ✅ direct unannounced `SUBSCRIBE` on `moq-transport` moved into standalone [ietf-unannounced-subscribe](/quest/0.22.x/ietf-unannounced-subscribe.md) in `0.22.x` (no longer waiting for `0.23` `single-session.md`); this quest documents `0.22.0`'s behavior only if it lands before `ietf-unannounced-subscribe.md`.

- Update the Standards page under `doc/` with a clear note stating that `moq-dev` readers subscribe only to announced broadcasts and that publishers serving `moq-dev` clients should send `PUBLISH_NAMESPACE` or answer `SUBSCRIBE_NAMESPACE`. If [ietf-unannounced-subscribe](/quest/0.22.x/ietf-unannounced-subscribe.md) has already landed and removed that limitation from the Standards page, close this quest without re-adding the `0.22.0` note.

## Closes

- [#10674](https://github.com/moq-dev/moq/issues/10674)

## Related

- [Direct unannounced SUBSCRIBE, FETCH, and TRACKS on moq-transport](/quest/0.22.x/ietf-unannounced-subscribe.md) - lifts this limitation in `0.22.x` (superseding the earlier `single-session.md` dependency)
