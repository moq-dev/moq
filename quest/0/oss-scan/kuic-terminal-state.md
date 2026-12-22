# [S] Make kuic's draining and drained states terminal

## Goal

Once a `kuic` connection drains, no packet can move it back or make it report `Drained` twice, on tokio and `io_uring`.

## Plan

From the 2026-12-15 security scan (ANT-2026-61LJBDSQ). The fix plan is in private advisory [GHSA-9x36-8hx2-p69f](https://github.com/moq-dev/moq/security/advisories/GHSA-9x36-8hx2-p69f). Keep its details out of the PR, commits, and test comments until it publishes.

Keep the change small enough to backport, and record it in `rs/kuic/README.md`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-61LJBDSQ.
```
