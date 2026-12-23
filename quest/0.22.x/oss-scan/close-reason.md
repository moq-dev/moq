# [XS] Log a peer's close reason once

## Goal

A peer's transport close reason appears in one log line, where the connection closes, not once per track.

## Plan

From the 2026-12-15 security scan (ANT-2026-1YO2GG55).

`rs/moq-net/src/error.rs` copies the whole reason into `Transport(..)`, which "subscribe error" then repeats per subscription. Keep only the code there, as application closes already do. Escaping newlines is planned by [#13058](https://github.com/moq-dev/moq/pull/13058). Public API: the error's text changes. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-1YO2GG55.
```
