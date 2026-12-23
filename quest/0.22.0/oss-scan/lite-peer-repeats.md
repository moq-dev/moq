# [M] Make repeated moq-lite publisher messages idempotent

## Goal

A second Group Stream for one group on one subscription is refused, and a repeated SUBSCRIBE_OLD, SKIP, or DROP costs constant time.

## Plan

From the 2026-12-15 security scan (ANT-2026-4AU1NNWR, P8PU6I3P):

- `place` in `rs/moq-net/src/lite/subscriber.rs` parks a second stream without asking whether this subscription already carries the group. Refuse it as `Duplicate`, as the draft forbids it, and count holds per arriving copy instead of listing them.
- `drop_from` and `Drops::change` rewrite an identical verdict and wake every reader, after `give_up_held` walks the cached groups in range. Return before touching readers when the runs already carry the verdict, and walk only newly named keys.

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#13244](https://github.com/moq-dev/moq/pull/13244)): ✅ keep this simple with an O(1) track-level idempotency check/bound; do NOT add per-subscription LRU verdict histories (such as `#13244`'s 3x1,024-run LRU across Rust and JS).

Don't fold the runs at a fixed count, since that would swallow a legitimate first verdict. Check `js/net`, whose cousins are [#13102](https://github.com/moq-dev/moq/issues/13102) and [#13111](https://github.com/moq-dev/moq/issues/13111). Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-4AU1NNWR.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-P8PU6I3P.
```
