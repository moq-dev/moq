# [XS] Refuse JS Requests.createGroup/createFrame writes after track release

## Goal

Restrict JS `Requests.createGroup` and `Requests.createFrame` post-release writes in `js/net/src/track.ts` to fill accepts so they fail after track release just as Rust `moq-net` does, with mirrored parity tests on both sides once PR #12343 lands.

Non-goals: changing post-release fill-accept behavior (`FillGroups::accept` / JS fill accepts) or wire formats.

## Plan

Context: found during merge-refresh review of [moq-dev/moq#12343](https://github.com/moq-dev/moq/pull/12343). After a track is released while its `track::Requests` handler still serves history:
- Rust (`rs/moq-net/src/model/track/producer.rs`, `Writer::admit_group`) refuses every `Requests` write with `Error::Closed` once `outcome.is_released()`, permitting only fill accepts (`FillGroups::accept` through `modify_fill`).
- JS (`js/net/src/track.ts`, `#writable` -> `#takes`) still allows writes below the cut through `requests.createGroup(frame)` and `requests.createFrame(info)`.

Steps:
- In `js/net/src/track.ts`, restrict post-release `#takes` / `#writable` writes so only the fill-accept path may write after release, making `Requests.createGroup` and `Requests.createFrame` refuse after release to match Rust.
- Add mirrored regression tests on both Rust (`rs/moq-net`) and JS (`js/net`) proving post-release `Requests` group/frame writes are refused while fill accepts below the cut continue to work.
- Verify with `just test js`, `just test rs`, and `just ci`.

Public API: none (behavior parity). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#12343](https://github.com/moq-dev/moq/pull/12343) lands non-live track retention across Rust and JS; check the PR is merged.

## Closes

- [#12450](https://github.com/moq-dev/moq/issues/12450)
