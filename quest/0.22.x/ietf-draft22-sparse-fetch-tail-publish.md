# [S] Publish sparse FETCH tails on drafts 20 and 22 after subscriber rollout

## Goal

A cold two-hop `moq-transport-22` relay delivers every retained group of a sparse timed track in order. A standalone FETCH carries the publisher's proof of the empty tail even when the live join has yet to supply `PRIOR_GROUP_ID_GAP`.

## Required

- [/quest/0.22.0/ietf-two-hop-sparse-fetch-tail.md](/quest/0.22.0/ietf-two-hop-sparse-fetch-tail.md)

## Plan

Enable Step 1's trailing marker on draft-20/22 Rust and JS publishers. Decide coverage before sending `FETCH_OK` in `rs/moq-net/src/ietf/publisher/respond.rs` and `js/net/src/ietf/fetch_serve.ts`. Require all of the following for a standalone FETCH.

- The answer does not end the track and `last < requested.group`.
- `FindLast` or its JS counterpart proved the entire tail after `last` was skipped.
- The requested prefix `start..last` already contains a declared skip. This protects dense ranges on released Rust viewers that reject any `EndOfRange`.

For a whole end (`requested.object == 0`), set `FETCH_OK.end_location = { group: requested.group, object: WHOLE_GROUP }` using `WHOLE_GROUP = (1 << 62) - 1`. Immediately after writing the last group, emit a trailing `EndOfRange(WHOLE_GROUP)` with reason `END_OF_NON_EXISTENT_RANGE` through that same group ID `requested.group`. For a bounded request use the inclusive `requested.object - 1` in both places. Preserve existing answers and stream ends elsewhere.

### Verification

- Run cold two-hop `moq-transport-22` with 5 groups at `60000, 60200, 60400, 60600, 60800 ms` and 200 groups at 200 ms spacing. Read ascending `Range::ALL` with no warm-up. Require every group in order without a `Stream(NotFound)` gap.
- Exercise standalone draft-20/22 FETCHes from both publishers. Assert matching answer and marker for whole and bounded tails, no new marker on a dense prefix, and no skip for an outstanding group.
- Run `just test interop --all` and `just test wire-compat`. Check the fixed published `@moq/net` decoder against both publishers, verifying it stays connected and records the whole-group skip. Run `just ci` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: extend coverage using existing draft-20/22 FETCH fields and `END_OF_NON_EXISTENT_RANGE`.

## Waiting

- moq-dev/moq: publish an `@moq/net` release from `release` with Step 1's subscriber support. Check `npm view @moq/net version` and inspect the corresponding release tag for `bound: bigint | undefined` and `end.object === WHOLE_GROUP`. Verify the newest and previous releases interoperate before enabling emission. A client like `@moq/net@0.22.3` would disconnect on this answer, so keep Step 1 publisher behavior while such a client is in the supported rollout pair.

## Closes

- [#14397](https://github.com/moq-dev/moq/issues/14397)
