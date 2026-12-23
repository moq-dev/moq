# [S] Drop empty retired HLS renditions

## Goal

Catalog updates never leave behind a rendition that listed nothing.

## Plan

From the 2026-12-15 security scan (ANT-2026-EHTZCODF).

`retire` (`rs/moq-hls/src/export/rendition.rs`) links itself as `previous` whenever a segment is open, even one its replacement will skip, and `inherited` cuts only the oldest. Hold the lineage as one flat list on the current rendition: a replacement drops every member that is closed with no rows, and counts `pending` only for a segment at or past `claim.start`. That also removes a recursive drop that can overflow the stack. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-EHTZCODF.
```
