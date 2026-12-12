# [XS] Announce the pluggable crypto provider

## Goal

People who asked to run MoQ's native transports without rind know they can now install any
rustls provider, and `doc/lib/rs/index.md` explains how.

## Plan

Decided 2026-11-30 (maintainer, merge pick on [moq-dev/moq#10027](https://github.com/moq-dev/moq/pull/10027)): ✅ keep this follow-up.

- Write the "Another crypto provider" section of `doc/lib/rs/index.md` from its TODO notes; the
  maintainer writes this copy.
- Reply to the downstream request that asked for a ring or aws-lc-rs option, pointing at the
  docs and the release that ships it.

## Waiting

- Maintainer (action): write the docs section and reply to the downstream request once the
  release carrying the change is out; verify the section renders at moq.dev.
