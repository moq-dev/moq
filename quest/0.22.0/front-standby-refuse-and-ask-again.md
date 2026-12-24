# [S] Fix Front::refuse draining cleanup and Front::ask_again detour state

## Goal

With standbys enabled, a track whose better route refuses it and whose standby route then fails and refuses reports the refusal instead of hanging forever, and a track whose better route answers `Unroutable` once and later serves on retry clears its stale `detour` so standbys keep protecting it against future stalls.

Non-goals: changing public API or wire format.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13680](https://github.com/moq-dev/moq/issues/13680) and [moq-dev/moq#13681](https://github.com/moq-dev/moq/issues/13681) (standbys added in [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314)).

### Code context

- `rs/moq-net/src/model/front.rs:1162-1166` (`Front::refuse`): returns to the old copy (`TrackState::Spliced { source: draining }`, `track.detour = back`) without clearing `track.draining`, unlike `Front::revert` (`:1611`) and `Front::drop_alternate` (`:1672`). When that copy later fails and its source refuses, `revert` treats the ended copy as still being served, hanging the reader (#13680).
- `rs/moq-net/src/model/front.rs:1303-1312` (`Front::ask_again`): queries the serving source while leaving `track.detour` set. Once the serving source serves the track, `standby_routes` (`:1380`) computes `reading = track.detour.unwrap_or(serving.route)` and skips the wrong route, leaving the serving route unprotected against stalls (#13681).
- Clearing `track.draining` in `Front::refuse` interacts directly with `Front::ask_again`'s `track.draining == Some(draining)` guard at `:1309`.
- `rs/moq-net/src/model/front.rs:1755` (`assert_standbys`): checks route-use and `detour` invariants in test builds.
- `js/net/src/resume.ts:4893` (`#runWatch`): JS standby watch loop to check against both sequences.

### Approach

1. Introduce one shared "return to the old copy" helper in `rs/moq-net/src/model/front.rs` used by `Front::refuse`, `Front::revert`, and `Front::drop_alternate`, reconciling `track.draining` cleanup with `Front::ask_again`'s `:1309` guard and clearing `track.detour` when `ask_again` queries the serving source.
2. Extend `assert_standbys` (`rs/moq-net/src/model/front.rs:1755`) so stale `draining` and `detour` states are caught directly in tests.
3. Add both failing sequences to `rs/moq-net/src/model/front/tests.rs` (plus end-to-end origin/simulated-time coverage as needed).
4. Run `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`) to confirm the TLA+ failover model passes.
5. Port both test sequences to `js/net` (around `js/net/src/resume.ts:4893`) to verify JS behavior and fix if JS shares either bug.

Public API: none. Wire: none.

## Closes

- [#13680](https://github.com/moq-dev/moq/issues/13680)
- [#13681](https://github.com/moq-dev/moq/issues/13681)
