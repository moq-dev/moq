# [XS] Remove deprecated Park::hold in kio 0.8

## Goal

`kio::Park` removes the deprecated `Park::hold` method in `kio` 0.8 (`phase = "breaking"`), leaving `Park::poll(cx, f)` as the sole polling API so pinned idle wakers are unrepresentable.

Non-goals: changing `Park::poll` semantics.

## Plan

Split from [moq-dev/moq#10810](https://github.com/moq-dev/moq/issues/10810) per the 2026-12-06 maintainer decision: ship `Park::poll` + `#[deprecated]` `Park::hold` additively in `kio 0.7.x`, then remove `Park::hold` in the next breaking `phase = "breaking"` cycle.

Steps:
- Delete `Park::hold` from `rs/kio/src/waiter.rs` and update `rs/kio/MIGRATE.md` and `rs/kio`'s API snapshot.

Public API: breaking in `kio` (lands in `phase = "breaking"`). Wire: none.

## Required

- [Add Park::poll and deprecate Park::hold in kio 0.7.x](/quest/0.22.x/kio-park-poll.md) - introduces `Park::poll` and migrates workspace callers

## Related

- [#10810](https://github.com/moq-dev/moq/issues/10810)
