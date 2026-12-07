# [S] Fix MSF names_catalog dropping parent broadcasts that match a path suffix

## Goal

MSF catalog production and consumption only treat a rendition as self-hosted when it actually names the catalog broadcast, not when a parent broadcast path happens to match a suffix of the catalog path, unblocking [moq-dev/studio#377](https://github.com/moq-dev/studio/pull/377).

Non-goals: changing hang relative-path syntax (`"."`, `".."`).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10841](https://github.com/moq-dev/moq/issues/10841).

Root cause verified on `main`: `rs/moq-mux/src/catalog/msf/mod.rs:21-28` (`names_catalog`) checks `namespace.ends_with(&base) || base.ends_with(&namespace)`. For a catalog at `composition/composition` with `broadcast = Relative::new(".")` (resolving to `composition`), `base.ends_with(&namespace)` is true, so `to_msf_media` (`rs/moq-mux/src/catalog/producer.rs:1782-1784`) silently drops the rendition and `from_msf` (`rs/moq-mux/src/catalog/msf/consumer.rs:142-145`) misroutes it to the catalog's own broadcast.

Steps:
- On produce (`to_msf_media`), `target` is already resolved from `base` in the same coordinate space, so only `target == base` means self.
- On consume (`from_msf`), fix `names_catalog` so a shorter wire namespace is never misclassified as self just because it equals a suffix of `base` (preserve only legitimate origin-prefix matching if needed, and verify against existing MSF origin-prefix tests). Check JS `@moq/hang` if it mirrors `names_catalog`.
- Add regression tests covering `composition/composition` with `Relative::new(".")` on both produce and consume.

Public API: none. Wire: none.

## Closes

- [#10841](https://github.com/moq-dev/moq/issues/10841)
