# [S] Look up timed Object IDs without rescanning the group

## Goal

Finding a frame by Object ID in a timed group takes logarithmic time.

## Plan

From the 2026-12-15 security scan (ANT-2026-ZICONT99).

`Consumer::timed_id` and `timed_frame` (`rs/moq-net/src/model/group.rs`) walk from frame 0 under the group lock. IDs rise with the frame index, so keep sparse checkpoints and search them. moq-transport only, so nothing more, and no API.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-ZICONT99.
```

## Waiting

- moq-dev/moq: [#13068](https://github.com/moq-dev/moq/pull/13068) merges or closes, since it rewrites group storage. Check: its state on GitHub.
