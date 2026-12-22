# [S] Keep archive keys distinct on case-folding stores

## Goal

Two broadcast paths that differ only in letter case, or in a trailing dot or space, never share a recording folder on any store.

## Plan

From the 2026-12-15 security scan (ANT-2026-NKYF6SF2).

Decided 2026-12-22 (maintainer): ✅ percent-encode uppercase letters on every store (rejected: only on `file://`, which would change a recording's path when copied; leaving it documented).

Encode in `key()` (`rs/moq-cli/src/archive.rs`). Each uppercase letter grows to three bytes, which can push a path segment past a filesystem's 255-byte name limit. That ends its own recording, with an error naming the segment: raise it inside the recording's task, since an error from `key()` ends the whole export. Test that another broadcast keeps recording. Leave the `@token` alone, since its doc promises it matches the HLS URLs. After upgrading, a path with uppercase letters starts a new recording folder, and older recordings replay from their old one. List that under the PR's `## Impact` for the cut's migration notes.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-NKYF6SF2.
```
