# [XS] Bound the prefix count in a grant

## Goal

A grant's prefix set is bounded in size at validation so rooting it never causes excessive copying, with zero regression on the normal single-prefix case.

## Plan

From the 2026-12-15 security scan (ANT-2026-Z665I0UL).

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#13216](https://github.com/moq-dev/moq/pull/13216)): ✅ replace the boxed lazy-materialized root cache (which regressed the normal single-prefix case by +7-13% for grants coming from a trusted auth server) with a simple grant prefix-count bound at validation in Rust (`moq-auth` / `kixel-net`) and JS (`js/auth` / `js/net`).

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-Z665I0UL.
```
