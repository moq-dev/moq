# [XS] Name an HLS include by a short hash

## Goal

An HLS include's URLs carry a fixed-length hash of its ID, so a long ID is no longer repeated in every rendition's URL.

## Plan

From the 2026-12-15 security scan (ANT-2026-9Q6ENL49).

Decided 2026-12-22 (maintainer): ✅ hash the ID, as identities already are (rejected: a length limit on IDs). It waits for the breaking phase because `moq_hls::export::Include::id` is documented as the parent catalog's ID, and a parsed URL can no longer give that.

Rename the field to say what it holds, and update the URL shape in the `Include` docs and `doc/bin/hls.md`. Include URLs from before the upgrade return 404. Mark the PR title with `!` and state the migration under `## Impact`.

Public API: breaking (`export::Include::id`). Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-9Q6ENL49.
```
