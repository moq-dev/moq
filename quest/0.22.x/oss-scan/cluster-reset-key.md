# [S] Give the cluster listener its own reset key

## Goal

The cluster port and the public port never produce a valid stateless-reset token for each other's connections, and cluster links still reset quickly after a crash.

## Plan

From the 2026-12-15 security scan (ANT-2026-7ZRRTUUG).

Decided 2026-12-22 (maintainer): ✅ derive a separate key from the operator's secret with a role label (rejected: dropping the key on that port, which makes links wait out the idle timeout after a crash).

`rs/moq-relay/src/cluster/listen.rs` clones the public config, reset key included. Add a label field to `moq_tokio::listen::Reset` and set it there. Links open across the first restart after upgrading wait one idle timeout. [#13105](https://github.com/moq-dev/moq/pull/13105) edits the same files. Public API: additive. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-7ZRRTUUG.
```
