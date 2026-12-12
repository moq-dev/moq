# [S] Serve mid-group timed local copies over moq-transport egress

## Goal

Have `GroupServe` (`rs/moq-net/src/ietf/publisher.rs`) obtain a timed group's head from frame 0 when a local non-relayed copy starts past frame 0, so `moq-transport` egress derives `moq-timestamp` Object IDs and serves the group instead of refusing it with `Unsupported`.

## Plan

- Culprit context: [moq-dev/moq#10632](https://github.com/moq-dev/moq/pull/10632) switched drafts 18, 20, and 22 (alongside draft 23) to `moq-timestamp` Object IDs, so `GroupServe::describe` now refuses any timed `moq-lite-07` copy starting at `first_frame > 0` across all drafts.
- Obtain the group's head from frame 0 (as `FindFetch` does for `FETCH`), then derive `moq-timestamp` Object IDs and serve the group so delivery does not depend on what the local copy happens to hold.
- Add tests across all supported `moq-transport` drafts (18, 20, 22, 23) serving a timed local copy starting mid-group.

## Closes

- [#10657](https://github.com/moq-dev/moq/issues/10657)
