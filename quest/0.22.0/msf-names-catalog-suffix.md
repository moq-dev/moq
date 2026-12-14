# [S] Publish MSF renditions on shorter suffix namespaces after readers ship

## Goal

Publish parent renditions such as `composition/composition` referencing `.` on `composition`, unblocking [moq-dev/studio#377](https://github.com/moq-dev/studio/pull/377).

## Plan

Decided 2026-12-07 (maintainer, /quest-plan): MSF readers treat only the exact catalog path or a namespace ending in the full nonempty catalog path as self. Shorter namespaces resolve from the connection root. Publishers behind a relay-prepended prefix should omit the namespace for self tracks. Keep hang relative paths, public API and wire shape unchanged.

[The reader fix](https://github.com/moq-dev/moq/pull/11681) keeps the producer compatible with old readers, which would play the child's same-named track for a parent rendition. Once both readers ship, remove only the reversed `names_catalog(base, &target)` check in `rs/moq-mux/src/catalog/producer.rs`. Keep omitting the namespace for exact self and refusing longer targets such as `guest/studio` from `studio`.

Update the producer refusal test and round-trip a parent rendition through MSF and both readers. Verify that `composition/composition` with `broadcast: "."` emits `namespace: "composition"` and resolves back to the parent.

## Waiting

- moq-dev/moq: Verify published releases of both `moq-mux` on crates.io and `@moq/watch` on npm include [the reader fix](https://github.com/moq-dev/moq/pull/11681) by checking the namespace predicates in the published packages.

## Closes

- [#10841](https://github.com/moq-dev/moq/issues/10841)
