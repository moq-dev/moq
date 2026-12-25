# Split moq-net's largest production monoliths

## Goal

Break `rs/moq-net`'s seven largest pure-production source files (63.9k lines combined: `model/origin.rs` 13.6k, `ietf/publisher.rs` 10.1k, `ietf/subscriber.rs` 9.4k, `lite/subscriber.rs` 9.0k, `lite/publisher.rs` 8.6k, `model/group.rs` 7.6k, and `model/track/state.rs` 5.7k) into cohesive private submodules with zero behavior, wire, or public API changes so agents and reviewers can read and edit targeted subsystems without loading 8k-14k-line files or taking broad merge conflicts.

Non-goals: changing runtime behavior, locking semantics, wire encodings, or public APIs; rewriting `moq-net` internals; splitting `rs/moq-mux/src/container/ts` (owned by [kodecs-mpegts](/quest/0.24/kodecs-mpegts.md)); or pruning/sharding test files (tracked separately in [prune-tests/moq-net](/quest/0.24/prune-tests/moq-net.md)).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` agent-DX audit): ✅ decompose `moq-net`'s seven largest production monoliths in four independent, zero-behavior-change `[M]` quests in `0.22.0`, leaving `moq-mux/ts` to `kodecs-mpegts` and splitting `moq-hls/src/export/rendition.rs` in [split-hls-rendition](/quest/0.22.0/split-hls-rendition.md) (rejected: also splitting `moq-mux/ts`; skipping production splits and relying only on test pruning).

Each child quest is strictly structural (moving types and `impl` blocks into private submodules and re-exporting crate-internal items as needed), preserves all `verus_spec` / `verus!` / `proof!` annotations and existing `pub` / `pub(crate)` paths verbatim, updates any still-present `test/drill/mutations/*.patch` targets (`superseded-groups-never-expire.patch`, `relay-withdraws-lost-publisher.patch`, `subscriber-leaks-broadcasts.patch`) and `.claude/skills/verify-{failover,resume}/SKILL.md` Coverage paths when a named function moves into a new submodule, and verifies with `just ci` and `just api-diff --deny` (plus `just rs verify` if any Verus-annotated file moves).

This epic has no work of its own beyond its four independent child quests (`origin`, `lite`, `ietf`, `group-and-track-state`) and completes when they merge.

Public API: none. Wire: none.

## Related

- [Split moq-hls export/rendition.rs into domain submodules](/quest/0.22.0/split-hls-rendition.md) - sibling production-monolith split in `moq-hls`
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - cleaner crate extraction once `lite/` and `ietf/` are decomposed
- [Prune the rest of rs/moq-net's tests that other checks already prove](/quest/0.24/prune-tests/moq-net.md) - complementary test-suite reduction
