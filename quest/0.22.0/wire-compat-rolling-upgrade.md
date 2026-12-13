# [M] Exercise a live reader through a mixed-version relay upgrade and rollback in wire-compat

## Goal

`just test wire-compat` (`test/interop/compat.sh`) runs an automated two-relay mixed-version topology exercising a live reader across both rolling upgrade (`released` -> `current`) and rollback (`current` -> `released`), reporting candidate SHA, released relay version, negotiated wire version, and failing direction.

Non-goals: slowing `release-checks.yml` past `release-checks-fast.md`'s 20-minute target.

## Plan

Tracked in [moq-dev/moq#10247](https://github.com/moq-dev/moq/issues/10247).

Today `test/interop/compat.sh` stages both `current` and `released` `moq-relay` binaries but tests only one relay at a time, leaving the cut quests (`quest/0.22.0/release/cut.md`, `quest/0.24/cycle-cut.md`) to rehearse mixed-version upgrade and rollback by hand.

Steps:
- Add a two-relay mixed-version test cell to `test/interop/compat.sh` exercising a live reader through graceful drain (GOAWAY) / failover across both `released` -> `current` upgrade and `current` -> `released` rollback.
- Record candidate SHA, released relay version, negotiated wire version, and direction on failure, and verify runtime stays short enough for `release-checks.yml`.

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks](/quest/m3/ci/release-checks.md) - runs `just test wire-compat`

## Closes

- [#10247](https://github.com/moq-dev/moq/issues/10247)
