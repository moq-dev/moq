# [M] Let a mux source's bindings own its sibling broadcasts

## Goal

An exporter holds a referenced broadcast only while a rendition still reads from it.

## Plan

From the 2026-12-15 security scan (ANT-2026-X5C9UOIC). `rs/moq-mux/src/source.rs` keeps a strong `broadcast::Consumer` per path it ever resolved. Keep a weak entry per sibling and a strong one in each `Binding`; dropping the last removes the entry. Only the source's own path is held for good. `Source::subscribe_track` returns a subscriber without its binding, so its entry must last as long as that subscriber. Test a rendition moving from A to B and back, and that resolving a path again while a `subscribe_track` subscriber is live gives the same broadcast. [#13062](https://github.com/moq-dev/moq/pull/13062) widens who resolves references, so land this first. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-X5C9UOIC.
```
