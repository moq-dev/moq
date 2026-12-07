# [XS] Document that moq-dev readers require broadcast announcements on the Standards page

## Goal

Document on the Standards documentation page that `moq-dev` readers subscribe only to announced broadcasts (`PUBLISH_NAMESPACE` or `SUBSCRIBE_NAMESPACE`) and do not fall back to unannounced `SUBSCRIBE` when a `moq-transport` publisher refuses `SUBSCRIBE_NAMESPACE`.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10674](https://github.com/moq-dev/moq/issues/10674)): ✅ keep requiring announcements and document this requirement on the Standards page so other `moq-transport` implementations (such as MediaMTX) know what `moq-dev` expects (rejected: falling back to direct `SUBSCRIBE` when `--broadcast` is named and `SUBSCRIBE_NAMESPACE` returns `NOT_SUPPORTED`).

Decided 2026-12-06 (maintainer, `/quest-plan` on [single-session moq-net](/quest/m3/kixel-net/single-session.md)): ✅ supersedes the 2026-12-05 rejection for `0.23` by adding direct unannounced `SUBSCRIBE` on single-session `moq-net` clients once routing decouples from `Session`; this quest stays to document `0.22.0`'s behavior until `0.23` lands.

- Update the Standards page under `doc/` with a clear note stating that `moq-dev` readers subscribe only to announced broadcasts and that publishers serving `moq-dev` clients should send `PUBLISH_NAMESPACE` or answer `SUBSCRIBE_NAMESPACE`. If [single-session moq-net](/quest/m3/kixel-net/single-session.md) has already landed and removed that limitation from the Standards page, close this quest without re-adding the `0.22` note.

## Closes

- [#10674](https://github.com/moq-dev/moq/issues/10674)

## Related

- [Single-session moq-net](/quest/m3/kixel-net/single-session.md) - lifts this limitation for single-session clients in `0.23`
