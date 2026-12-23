# [S] Debounce MPEG-TS SI expiry

## Goal

Tables that expire at staggered times publish one snapshot per debounce period.

## Plan

From the 2026-12-15 security scan (ANT-2026-3V1MCRK9). `rs/moq-mux/src/container/ts/si.rs` clears `last_cut` for each expired generation, so every expiry copies the whole table set. Give retractions their own debounce, and let one that empties the table go at once. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-3V1MCRK9.
```

## Related

- [Simplify TS import](/quest/0.24/ts-simplify-import.md)
