# [S] Stop unchanged auth and alias state from waking every stream

## Goal

On a moq-transport session, issuing a request token wakes only the token it replaces, and retiring no alias wakes nobody.

## Plan

From the 2026-12-15 security scan (ANT-2026-5Q7V6IW1, KQJJY6OC), ordinary performance bugs:

- `Scoped::new` (`rs/moq-net/src/auth.rs`) bumps a counter inside the watched state, and `Scoped::issue(None)` takes it mutably. Move the counter out, and write only when the scope or the link's newest token changes: `Issued::closed` waits on the latter even when the scope stays the same.
- `forget_retired_track` (`ietf/subscriber.rs`) takes the alias table mutably before looking for a tombstone. Look first.

[#13071](https://github.com/moq-dev/moq/pull/13071) edits `auth.rs`. Per-alias wait lists aren't worth their code in this layer.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-5Q7V6IW1.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-KQJJY6OC.
```
