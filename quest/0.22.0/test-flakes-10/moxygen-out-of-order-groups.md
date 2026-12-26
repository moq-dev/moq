# [S] Allow out-of-order group delivery in Moxygen conformance verifier

## Goal

Moxygen's conformance test verifier (`moxygen/moqtest/MoQTestClient.cpp:937-944` in pinned Moxygen `aaa50a77`) stops spuriously failing when QUIC delivers independent group streams out of order, while preserving strict validation of per-group object order, duplicates, group range/increment, and strictly ordered FETCH.

Non-goals: adding retries or looser assertions; weakening per-group object ordering, duplicate detection, group range/increment checks, or single-stream FETCH ordering; changing public APIs or wire behavior.

## Plan

Imported 2026-12-25 from [moq-dev/moq#14236](https://github.com/moq-dev/moq/issues/14236).

Sequence after open PR [moq-dev/moq#14187](https://github.com/moq-dev/moq/pull/14187), which also edits `nix/moxygen-profile.patch`.

### Verified context (`origin/main`)

- `nix/moxygen-sources.nix:5` pins `facebookexperimental/moxygen` at `aaa50a77f90ebe6e7df0835b845dcf93882ec3bb`; `nix/moxygen.nix:37` applies `nix/moxygen-profile.patch`.
- `test/ietf-conformance/README.md:104-112` (`## Known verifier flake`) documents the `Group Mismatch` flake from the verifier's single per-subscription cursor and notes that the fix is per-group cursors in `nix/moxygen-profile.patch` rather than retries.
- In pinned Moxygen `aaa50a77`, `MoQTestClient::validateSubscribedData` (`moxygen/moqtest/MoQTestClient.cpp:895`, group check at `:937-944`) checks `header.group != state.expectedGroup` against a single cursor, which spuriously fails when independent group streams reorder in flight.

### Approach

1. Patch `MoQTestClient` in `nix/moxygen-profile.patch` (`moxygen/moqtest/MoQTestClient.cpp` and `moxygen/moqtest/MoQTestClient.h`) to track per-group object cursors for SUBSCRIBE instead of one global `state.expectedGroup`.
2. Update the dependent logic in `MoQTestClient.cpp`:
   - the object ID check in `validateSubscribedData` (`:895`, `:937-944`),
   - `adjustExpectedForOneSubgroupPerGroup` (`:1061`), deciding completion from the `expectedObjects_` scoreboard rather than the single cursor,
   - `seedCursor` (`:1267`), and
   - `startReceiving` (`:1282`).
3. Keep per-group object ordering, duplicate detection, group range/increment checks, and single-stream FETCH strict ordering intact.
4. Update `test/ietf-conformance/README.md`: add out-of-order SUBSCRIBE group delivery to the `## Conformance profile` accepted list (`:67-73`) and remove the `## Known verifier flake` workaround section (`:104-112`) once fixed.

### Verification

- Add a deterministic verifier check (such as a Moxygen unit test carried in `nix/moxygen-profile.patch`) feeding the patched `MoQTestClient` reordered SUBSCRIBE groups (must pass), out-of-order objects within a group, duplicates, out-of-range/wrong-increment groups, and out-of-order FETCH (all must fail).
- Run `just test ietf-conformance` and `just check`.

Public API: none. Wire: none.

## Closes

- [#14236](https://github.com/moq-dev/moq/issues/14236)

## Related

- [moq-dev/moq#14187](https://github.com/moq-dev/moq/pull/14187) - also edits `nix/moxygen-profile.patch`; sequence after it lands
