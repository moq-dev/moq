# [S] moq-v4l moves to kodecs as k4l

## Goal

`rs/moq-v4l` lives in moq-dev/kodecs as `k4l`, with its history, published
on crates.io with a trusted publisher. moq-video depends on `k4l` by version,
and `moq-v4l` gets a final pointer release.

## Plan

Agent decisions (2026-11-29, /quest-plan):

- Move with history (`git filter-repo --path rs/moq-v4l`), keep the
  checked-in kernel bindings, and restart at `0.1.0`.
- The [vendor sync's v4l child](/quest/m3/vendor-sync/v4l.md) moves to
  kodecs's quest tree; delete it here, carrying its Plan over.

Public API: `moq-v4l` is replaced by `k4l`, with the same API under the new
crate name. Wire: none.

## Required

- [kodecs repository](/quest/m2/kodecs/repo.md) - somewhere to publish k4l from
