# [S] Fix MSF names_catalog dropping parent broadcasts that match a path suffix

## Goal

MSF catalog production and consumption in Rust (`moq-mux`) and JS (`@moq/watch`) resolve a track's namespace without dropping or silently misrouting a parent broadcast whose path happens to match a suffix of the catalog path (such as `composition/composition` -> `.`), unblocking [moq-dev/studio#377](https://github.com/moq-dev/studio/pull/377).

Non-goals: changing hang relative-path syntax (`"."`, `".."`).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10841](https://github.com/moq-dev/moq/issues/10841).

Root cause verified on `main`: `rs/moq-mux/src/catalog/msf/mod.rs:21-28` (`names_catalog`) and `js/watch/src/msf.ts:158-166` (`namesCatalog`) check `namespace.ends_with(&base) || base.ends_with(&namespace)`. For a catalog at `composition/composition` with `broadcast = Relative::new(".")` (resolving to `composition`), `base.ends_with(&namespace)` is true, so `to_msf_media` (`rs/moq-mux/src/catalog/producer.rs:1782-1784`) silently drops the rendition and both readers (`rs/moq-mux/src/catalog/msf/consumer.rs:76, 142-145`, `rs/moq-mux/src/container/ts/release.rs:530`, `js/watch/src/msf.ts:206`, `js/watch/src/broadcast.ts:644`) misroute it to self.

Why normal readers face a real protocol ambiguity: a relay scopes publisher and subscriber roots independently (`rs/moq-relay/src/cluster.rs:1945, 1961`), and normal readers (`consumer.rs:76`, `broadcast.ts:644`) receive only the local broadcast path `base` and the wire `namespace`. For `base = "anon/anon"` and wire `namespace = "anon"`, the reader cannot distinguish a parent broadcast `anon` from a publisher mounted under `/anon` repeating its own un-prefixed namespace `anon` (the `anon/conference.example.com/...` case tested at `consumer.rs:647` and `js/watch/src/msf.test.ts:364`).

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ drop `base.ends_with(&namespace)` so only `namespace == base` or `namespace.ends_with(&base)` means self (stripping any known local subscriber mount prefix from `base` first where available), adding zero IETF-only public API and resolving parent broadcasts like `composition/composition -> composition` cleanly in normal readers (rejected: keeping `base.ends_with(&namespace)` with an ambiguity error and optional caller-supplied publisher catalog namespace, which violated `AGENTS.md`'s no-IETF-public-API rule and still errored on normal `composition/composition` readers). Third-party MSF publishers behind a relay-prepended prefix omit `namespace` for self tracks (as MSF allows).

Steps:
- On **produce** (`rs/moq-mux/src/catalog/producer.rs:1782`, after readers ship; see Mixed versions): keep `target == base` omitting `namespace` (`None`, preserving exact-self renditions) and keep refusing distinct longer targets that readers interpret as self (`target.ends_with(&base)`, such as a catalog at `studio` referencing `guest/studio`), lifting only the shorter parent-suffix check (`base.ends_with(&target)`) so parent broadcasts like `composition/composition -> composition` are emitted and round-trip cleanly through both readers.
- On **consume** in both Rust (`rs/moq-mux/src/catalog/msf/mod.rs`, `rs/moq-mux/src/catalog/msf/consumer.rs`, `rs/moq-mux/src/container/ts/release.rs`) and JS (`js/watch/src/msf.ts`, `js/watch/src/broadcast.ts`): drop `base.ends_with(&namespace)` so only `namespace == base` or `namespace.ends_with(&base)` means self (updating the test expectations in `consumer.rs:608-616` (`namespace_must_be_expressible_as_a_relative_broadcast`: `catalog` under `room/catalog` becomes a parent, `x/room/catalog` stays self), the mounted-catalog test at `consumer.rs:632-657`, and `js/watch/src/msf.test.ts:364` to match). Accepted cost: a publisher mounted under a prefix that repeats its own un-prefixed namespace (the draft example's `anon/conference.example.com/...` self tracks) now resolves those tracks as a separate parent broadcast instead of self.
- Mounted readers: MSF namespaces are absolute in the publisher's root, so a reader rebases a parent namespace into its own root by prepending the subscriber mount prefix it knows (the same known prefix stripped from `base`), giving `tenant/composition` for namespace `composition` on a catalog at `tenant/composition/composition` mounted under `tenant`. A normal reader that knows no mount resolves against its own connection root, so a reader mounted under a prefix it cannot see may resolve a parent to the wrong path; that is the accepted cost of adding no IETF-only public API (the rejected caller-supplied namespace option), and hang's relative references stay the mount-safe way to name a parent.
- Add regression tests in both `moq-mux` and `@moq/watch` covering `composition/composition` with parent `.` (`composition`), `anon/anon` with `namespace: "anon"`, a known-mount parent (`tenant/composition/composition` with mount `tenant` and `namespace: "composition"` resolving to `tenant/composition`), and the mounted draft-example self track resolving as a parent broadcast.
- Mixed versions (readers first): the catalog's JSON shape is unchanged; only which renditions a producer emits changes. An old reader resolves a parent rendition as self, so when the parent and the catalog's own broadcast both publish a same-named track (`composition` and `composition/composition` both publishing `video`), it plays the child's media for the parent's rendition. So land the Rust and JS reader change and the producer's refusal of `target.ends_with(&base)` first, keep refusing the parent suffix in the producer, then rewrite this quest to what remains: lifting the producer's `base.ends_with(&target)` refusal once a published release of `moq-mux` and `@moq/watch` carries the new readers.

Public API: none. Wire: none.

## Closes

- [#10841](https://github.com/moq-dev/moq/issues/10841)
