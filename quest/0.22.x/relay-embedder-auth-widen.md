# [S] Widen embedded relay sessions on in-band AUTH

## Goal

Allow embedded relay sessions admitted through `Cluster::scope` and served through `Admitted::serve` to widen publish and subscribe prefixes on in-band AUTH and lease re-checks just like network sessions, enforcing per-request path bounds through `moq_net::auth::Handle` across all protocol versions without loosening root, role, hidden, or link boundaries.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11111](https://github.com/moq-dev/moq/issues/11111) (follow-up to [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666), coordinating with [moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696)). Placed in `0.22.x-later` as Wave 2 patch-safe embedder parity.

Verified state:
- `Cluster::scope_session` (`rs/moq-relay/src/cluster.rs:2004-2027`) widens `bound.publish.path` and `bound.subscribe.path` to `moq_net::Prefixes::all()` while keeping `root`, `role`, mounts, stats/hidden exclusions, and `link`, relying on `moq_net::auth::Handle` (updated by `Refresh::authorize`) for per-request path enforcement.
- `Cluster::scope` (`cluster.rs:2030-2087`, exposed for embedders in `#10666`) pins the origins to the initial grant even though `Admitted::serve` installs `lease.preparing(...)` before the SETUP reply. That prevents `#10696`'s identity-admitted embedded sessions from widening paths via in-band token attach.

Implementation guidance:
- Widen the origin prefixes inside `Admitted::serve` (or via `scope_session` when creating an `Admitted` handle that can only be served through `Admitted::serve`), keeping strict initial-grant scoping for non-`serve` internal callers so no caller can obtain widened origins without `lease.preparing(...)` installed.
- Verify per-request path enforcement holds across `moq-lite-05/06/07` and `moq-transport` (announce, subscribe, fetch, publish, datagrams) and update `Admitted::serve` / `Cluster::scope` rustdocs.
- Add integration tests verifying an embedded session admitted with a narrow/empty grant widens publish and subscribe prefixes after in-band AUTH while staying bounded by its root, role, hidden, and link rules.

Public API: none (behavior and doc update on `#10666`'s `Admitted::serve`). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666) (`feat/relay-embedding`) merges to `main`. Check with `gh pr view 10666 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11111](https://github.com/moq-dev/moq/issues/11111)
