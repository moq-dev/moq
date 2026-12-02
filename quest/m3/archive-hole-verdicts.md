# [M] Answer moq-archive holes identically on live and historical reads

## Goal

`moq-archive` returns the same gap verdict (`Skipped` vs `NotFound`) for missing groups whether a subscriber reads them during live replay or later from historical storage, eliminating the live-vs-historical divergence in `rs/moq-archive/src/consumer/track.rs`.

Non-goals: breaking existing archived v2 objects without `2..=CURRENT` expand-before-contract decoding (`moq-dev/moq#10306`).

## Plan

Split out of [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178), tracked in [moq-dev/moq#10301](https://github.com/moq-dev/moq/issues/10301) (imported into `m3` 2026-12-02 as a shipped-code bug fix per the maintainer rule in [quest/README.md](/quest/README.md) that every open issue has a quest).

Today `Live::push` (`rs/moq-archive/src/consumer/track.rs`) calls `skip_groups(next..entry.sequence)` for holes during live replay, while `serve_stored` calls `drop_groups(gap..found.sequence)` (`NotFound`) for the exact same holes on historical fills because `rs/moq-archive/src/layout.rs` stores only entries and no skip runs.

Steps:
- Persist skip runs in `moq-archive` using the per-object version-bump rule settled in [moq-dev/moq#10292](https://github.com/moq-dev/moq/pull/10292) / [moq-dev/moq#10306](https://github.com/moq-dev/moq/pull/10306) (`2..=CURRENT` decoding, expand-before-contract, keeping v2 readers working on existing objects), or align live and historical hole answers consistently when skips are absent.
- Add integration tests verifying live replay and historical reads return identical gap verdicts for both skipped and missing runs across v2 and bumped-version archive objects.

Public API: none. Wire: none (on-disk object version bump with backward-compatible `2..=CURRENT` reader).

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - settles publisher gap semantics first

## Related

- [HLS archive VOD](/quest/m3/hls-archive-vod.md) - notes post-cut skip persistence via per-object version bump

## Closes

- [#10301](https://github.com/moq-dev/moq/issues/10301)
