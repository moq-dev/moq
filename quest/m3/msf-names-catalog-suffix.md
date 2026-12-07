# [S] Fix MSF names_catalog dropping parent broadcasts that match a path suffix

## Goal

MSF catalog production and consumption in Rust (`moq-mux`) and JS (`@moq/watch`) resolve a track's namespace without dropping or misrouting a parent broadcast whose path happens to match a suffix of the catalog path (such as `composition/composition` -> `.`), while preserving subscriber root-prefix mounting (such as `anon/...`), unblocking [moq-dev/studio#377](https://github.com/moq-dev/studio/pull/377).

Non-goals: changing hang relative-path syntax (`"."`, `".."`).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10841](https://github.com/moq-dev/moq/issues/10841).

Root cause verified on `main`: `rs/moq-mux/src/catalog/msf/mod.rs:21-28` (`names_catalog`) and `js/watch/src/msf.ts:158-166` (`namesCatalog`) check `namespace.ends_with(&base) || base.ends_with(&namespace)`. For a catalog at `composition/composition` with `broadcast = Relative::new(".")` (resolving to `composition`), `base.ends_with(&namespace)` is true, so `to_msf_media` (`rs/moq-mux/src/catalog/producer.rs:1782-1784`) silently drops the rendition and both readers (`rs/moq-mux/src/catalog/msf/consumer.rs:142-145`, `rs/moq-mux/src/container/ts/release.rs:530`, `js/watch/src/msf.ts:206`) misroute it to self.

Important constraint: a reader receiving only the wire `namespace` and local `base` cannot tell from `base.ends_with(&target)` alone whether a shorter wire namespace is the catalog itself seen through a subscriber root prefix (the existing `anon/...` mount case) or an actual parent broadcast of `base`.

Steps:
- On **produce** (`rs/moq-mux/src/catalog/producer.rs:1782`): `target` is resolved from `base` in the same coordinate space, so only exact equality (`target == base`) means self; never drop a parent broadcast because its path matches a suffix of `base`.
- On **consume** in both Rust (`rs/moq-mux/src/catalog/msf/consumer.rs`, `rs/moq-mux/src/container/ts/release.rs`) and JS (`js/watch/src/msf.ts`): pass the explicit root/wire-prefix mapping (or catalog wire namespace) into the MSF reader where the connection/origin root is known so self-vs-parent resolution is exact instead of guessing via `base.ends_with(&target)`; if a standalone helper has no root mapping, specify and test the exact rule consistently across Rust and `@moq/watch` so neither silently drops or misroutes parent tracks.
- Add regression tests in both `moq-mux` and `@moq/watch` covering both `composition/composition` with parent `.` (`composition`) and the subscriber root-prefix (`anon/...`) case.

Public API: none (or internal reader parameter plumbing if kept crate-private; escalate if any public `from_msf`/`toHang` signature needs a breaking change). Wire: none.

## Closes

- [#10841](https://github.com/moq-dev/moq/issues/10841)
