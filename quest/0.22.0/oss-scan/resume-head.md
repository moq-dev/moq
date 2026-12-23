# [S] Answer a route switch's bounds checks without cloning the group

## Goal

Checking whether a held group can serve another copy costs constant time, and its head is built once, by the copy that adopts it.

## Plan

From the 2026-12-15 security scan (ANT-2026-CZ04MM5U, 5A3DNO0Q).

`Handoff::head` (`rs/moq-net/src/model/group.rs`) clones every entry under the lock, and both `lend_head` (`resume/recover.rs`) and `held_at` (`resume/reader.rs`) call it only to learn a bound, once per poll or per reader. Have `Handoff` answer from its bounds, sharing one predicate with `take_head`.

[#13001](https://github.com/moq-dev/moq/pull/13001) edits `recover.rs`, and [#13068](https://github.com/moq-dev/moq/pull/13068) rewrites `group.rs`. Don't wait for the one-track failover plan ([#13065](https://github.com/moq-dev/moq/pull/13065)). Benchmark over group length and readers. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-CZ04MM5U.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-5A3DNO0Q.
```
