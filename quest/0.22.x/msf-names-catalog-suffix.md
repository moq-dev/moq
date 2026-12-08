# [S] Fix MSF names_catalog dropping parent broadcasts that match a path suffix

## Goal

MSF catalog production and consumption in Rust (`moq-mux`) and JS (`@moq/watch`) resolve a track's namespace without dropping or silently misrouting a parent broadcast whose path happens to match a suffix of the catalog path (such as `composition/composition` -> `.`), unblocking [moq-dev/studio#377](https://github.com/moq-dev/studio/pull/377).

Non-goals: changing hang relative-path syntax (`"."`, `".."`).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10841](https://github.com/moq-dev/moq/issues/10841).

Root cause verified on `main`: `rs/moq-mux/src/catalog/msf/mod.rs:21-28` (`names_catalog`) and `js/watch/src/msf.ts:158-166` (`namesCatalog`) check `namespace.ends_with(&base) || base.ends_with(&namespace)`. For a catalog at `composition/composition` with `broadcast = Relative::new(".")` (resolving to `composition`), `base.ends_with(&namespace)` is true, so `to_msf_media` (`rs/moq-mux/src/catalog/producer.rs:1782-1784`) silently drops the rendition and both readers (`rs/moq-mux/src/catalog/msf/consumer.rs:76, 142-145`, `rs/moq-mux/src/container/ts/release.rs:530`, `js/watch/src/msf.ts:206`, `js/watch/src/broadcast.ts:644`) misroute it to self.

Why normal readers face a real protocol ambiguity: a relay scopes publisher and subscriber roots independently (`rs/moq-relay/src/cluster.rs:1945, 1961`), and normal readers (`consumer.rs:76`, `broadcast.ts:644`) receive only the local broadcast path `base` and the wire `namespace`. For `base = "anon/anon"` and wire `namespace = "anon"`, the reader cannot distinguish a parent broadcast `anon` from a publisher mounted under `/anon` repeating its own un-prefixed namespace `anon` (the `anon/conference.example.com/...` case tested at `consumer.rs:647` and `js/watch/src/msf.test.ts:364`).

Steps:
- On **produce** (`rs/moq-mux/src/catalog/producer.rs:1782`): `target` is resolved from `base` in the same coordinate space, so keep the `target == base` branch that omits `namespace` for self tracks (`producer.rs:1794`), keep refusing distinct targets the readers' rule would mistake for self (`target.ends_with(base)`, such as `./catalog/room/catalog` from `room/catalog`, see `producer.rs:2168`), and stop refusing only targets that `base` ends with, so a parent broadcast is never dropped.
- On **consume** in both Rust (`rs/moq-mux/src/catalog/msf/consumer.rs`, `rs/moq-mux/src/container/ts/release.rs`) and JS (`js/watch/src/msf.ts`, `js/watch/src/broadcast.ts`): implement the decided rule below identically on both sides, and note the reader change in the moq-mux and @moq/watch changelogs so third-party publishers behind a relay prefix know to omit `namespace` for their own tracks.
- Add regression tests in both `moq-mux` and `@moq/watch` covering `composition/composition` with parent `.` (`composition`) and `anon/anon` with `namespace: "anon"` (both now resolve to the parent). Keep the draft-ietf-moq-msf-00 Example 1 cases (`conference123/alice`, `alice`), which exercise the retained `namespace.ends_with(&base)` rule; change only the `anon/conference.example.com/...` row (`consumer.rs:647`, `js/watch/src/msf.test.ts:364`) to expect the unmounted path.

Public API: none. Wire: none.

Decided 2026-12-08 (maintainer, /quest-run): drop `base.ends_with(&namespace)` in Rust and `@moq/watch` readers. Only `namespace == base` or `namespace.ends_with(&base)` means self, so a parent such as `composition/composition` -> `composition` always resolves; a third-party MSF publisher behind a relay-prepended prefix must omit `namespace` for its own tracks, as MSF allows. Rejected: keep the suffix match and error on collision (more code for a format we only need to round-trip our own catalogs through).

## Closes

- [#10841](https://github.com/moq-dev/moq/issues/10841)
