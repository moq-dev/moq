# [S] Fix MSF names_catalog dropping parent broadcasts that match a path suffix

## Goal

MSF catalog production and consumption in Rust (`moq-mux`) and JS (`@moq/watch`) resolve a track's namespace without dropping or silently misrouting a parent broadcast whose path happens to match a suffix of the catalog path (such as `composition/composition` -> `.`), unblocking [moq-dev/studio#377](https://github.com/moq-dev/studio/pull/377).

Non-goals: changing hang relative-path syntax (`"."`, `".."`).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10841](https://github.com/moq-dev/moq/issues/10841).

Root cause verified on `main`: `rs/moq-mux/src/catalog/msf/mod.rs:21-28` (`names_catalog`) and `js/watch/src/msf.ts:158-166` (`namesCatalog`) check `namespace.ends_with(&base) || base.ends_with(&namespace)`. For a catalog at `composition/composition` with `broadcast = Relative::new(".")` (resolving to `composition`), `base.ends_with(&namespace)` is true, so `to_msf_media` (`rs/moq-mux/src/catalog/producer.rs:1782-1784`) silently drops the rendition and both readers (`rs/moq-mux/src/catalog/msf/consumer.rs:76, 142-145`, `rs/moq-mux/src/container/ts/release.rs:530`, `js/watch/src/msf.ts:206`, `js/watch/src/broadcast.ts:644`) misroute it to self.

Why normal readers face a real protocol ambiguity: a relay scopes publisher and subscriber roots independently (`rs/moq-relay/src/cluster.rs:1945, 1961`), and normal readers (`consumer.rs:76`, `broadcast.ts:644`) receive only the local broadcast path `base` and the wire `namespace`. For `base = "anon/anon"` and wire `namespace = "anon"`, the reader cannot distinguish a parent broadcast `anon` from a publisher mounted under `/anon` repeating its own un-prefixed namespace `anon` (the `anon/conference.example.com/...` case tested at `consumer.rs:647` and `js/watch/src/msf.test.ts:364`).

Steps once the `## Waiting` decision below is settled:
- On **produce** (`rs/moq-mux/src/catalog/producer.rs:1782`): `target` is resolved from `base` in the same coordinate space, so only exact equality (`target == base`) means self; never drop a parent broadcast because its path matches a suffix of `base`.
- On **consume** in both Rust (`rs/moq-mux/src/catalog/msf/consumer.rs`, `rs/moq-mux/src/container/ts/release.rs`) and JS (`js/watch/src/msf.ts`, `js/watch/src/broadcast.ts`): implement the chosen disambiguation/error rule identically on both sides.
- Add regression tests in both `moq-mux` and `@moq/watch` covering `composition/composition` with parent `.` (`composition`), `anon/anon` with `namespace: "anon"`, and the subscriber root-prefix (`anon/conference.example.com/...`) case.

Public API: none (unless the chosen option adds an optional root/namespace parameter to a public MSF reader entrypoint). Wire: none.

## Waiting

- Maintainer: When an MSF track carries a shorter wire `namespace` that matches a suffix of local `base` (e.g. `base = "composition/composition"` or `"anon/anon"` with `namespace = "composition"` / `"anon"`), normal readers (`rs/moq-mux/src/catalog/msf/consumer.rs:76`, `js/watch/src/broadcast.ts:644`) only have `base` because the relay scopes publisher and subscriber roots independently (`rs/moq-relay/src/cluster.rs:1945, 1961`). How should Rust and `@moq/watch` readers resolve shorter wire namespaces?
  - Drop `base.ends_with(&namespace)` - only `namespace == base` or `namespace.ends_with(&base)` means self (and strip any known local subscriber mount prefix from `base` first where available), so parent broadcasts like `composition/composition` -> `composition` always resolve cleanly in normal readers; third-party MSF publishers behind a relay-prepended prefix must omit `namespace` for self tracks (as MSF allows)
  - Keep `base.ends_with(&namespace)` for unambiguous suffixes, error on collision (Recommended) - keeps the mounted-catalog case that `consumer.rs:647` and `js/watch/src/msf.test.ts:364` cover (`anon/conference.example.com/...` would otherwise resolve to the unmounted namespace), and only a genuinely ambiguous reference errors; allow optional caller-supplied publisher catalog namespace for exact resolution, and return an explicit ambiguity error when that mapping is absent and `namespace` is both a parent prefix and a suffix of `base` (note: normal readers on `composition/composition` without a mapping would then error instead of resolving the parent)

## Closes

- [#10841](https://github.com/moq-dev/moq/issues/10841)
