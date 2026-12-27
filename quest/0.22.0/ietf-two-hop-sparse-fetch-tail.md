# [M] Preserve proven-empty FETCH tails across two-hop moq-transport relays

## Goal

Deliver all retained groups of a sparse timed track in order through a cold two-hop `moq-transport` relay on drafts 18 and 23, and through a draft-22 relay warmed only by `Start::LATEST`. The relay must preserve the publisher's explicit skips without inventing any for groups that might still arrive.

Step 1 updates Rust and JS subscribers on drafts 18, 20, 22 and 23. Cold standalone draft-20/22 delivery needs the [Step 2 publisher change](/quest/0.22.x/ietf-draft22-sparse-fetch-tail-publish.md) after the fixed JS subscriber ships.

## Plan

Decided 2026-12-27: ✅ Ship subscriber support first. Use only the existing maximum varint `WHOLE_GROUP = (1 << 62) - 1` for a whole group. A private object value would reinterpret valid partial answers. Keep draft-20/22 publisher answers unchanged in Step 1 because `@moq/net@0.22.3` rejects an exclusive bound above `Number.MAX_SAFE_INTEGER` with a session-ending `ProtocolViolation`.

### Why the relay refuses the range

With the latest group at `60800000`, a cold relay may start backfill before it sees the gap on Object 0. Both hops then request `0..60800000`. The publisher finds group `60600000` and knows the remaining keys through `60799999` were skipped. The stream stops at the last existing group. On drafts 20/22 even the answer stops there, so the subscriber refuses the uncovered suffix. On draft 18 bare EOF only drops the suffix. Neither outcome proves a skip to the relay's own `FindLast`, so it refuses the viewer's entire range with `Stream(NotFound)`.

### 1. Publish the trailing proof and group gap in Rust

For a standalone FETCH with `!end_of_track && last < requested.group`, require proof that the publisher skipped `last + 1..=requested.group`. Keep `FindLast`, `proven_empty` and `tail_skipped` strict (`rs/moq-net/src/ietf/publisher/fetch.rs:804-810`). Preserve the separate handling for a declared track end.

- **Draft 18** keeps `FETCH_OK.end_location = requested`. Object 0 there covers the whole group and is safe for `@moq/net@0.22.3`. Emit a trailing `END_OF_NON_EXISTENT_RANGE` only when `start..last` already contains a declared skip. This protects dense ranges and requests starting at `last` because `moq-net@0.22.6` rejects any `EndOfRange` with `NotSupported` while the last group is still open.
- **Draft 23** emits the trailing marker unconditionally for a proven tail, after `EndOfGroup`. Keep `REQUEST_OK` without Largest when the request did not reach it. Encode the group delta against the prior entry.
- **Drafts 20/22** keep the existing `FETCH_OK.end_location` at the last actual group (`rs/moq-net/src/ietf/publisher/respond.rs:403-411`). Send no trailing marker beyond it.

In `FetchRangeWrite` (`respond.rs:803-934`), when sending the tail, carry the requested end through the writer. Advance `next` to `last.key + 1` and let the last group finish before calling `mark` through `requested.group`. Use `object = WHOLE_GROUP` if `requested.object == 0`, or `requested.object - 1` for a bounded end. Keep earlier markers whole.

In `FetchGroupWrite` (`advertise.rs:1669`, `subscribe.rs:3001`), send `skipped_below(key)` as `PRIOR_GROUP_ID_GAP` on Object 0 of joining FETCHes, fills and range FETCHes. For locally written groups require `ordinal == 0 && slice.skip == 0`. Preserve relayed properties without duplicating the gap or sampling it before the head arrives.

### 2. Preserve only explicit skips in Rust subscribers

- In `FetchRun::answer_end` and `answered` (`rs/moq-net/src/ietf/subscriber/ingest.rs:1847-1948`), recognize draft-20/22 `FETCH_OK.end_location.object == WHOLE_GROUP` before converting the inclusive object to an exclusive bound. Set `whole = true` and `bound = None` for the **named** group. Preserve request-range validation and refusal of any uncovered suffix. An answer establishes coverage only.
- On all four drafts, for a non-existent range reaching a new group, `RangeWriter::end_range` (`alias_fetch.rs:574-592`) skips `self.next..key`. Record `Hole::Skip` on `key` itself **only** when the decoded `at == WHOLE_GROUP`. Otherwise refuse that group with `NotFound`. Never infer a whole-group skip from `bound(key)` or from a suffix inside an existing group.
- Split `RunFill::end_range` (`ingest.rs:1062-1100`) the same way. Account for earlier groups first, then skip the marker's own group only for `nonexistent && at == WHOLE_GROUP`. A partial end takes the drop path. Keep unknown ranges, silent omissions and bare EOF on their existing refusal or drop paths.
- In `RunFill::take` and `GroupFetchObjects::poll` (`ingest.rs:1134, 2280`), apply `decoded.group_gap` on Object 0 using the checked `skip_received` logic of `GroupIngest::skip_prior`. This proves the preceding gap even when the join uses a fill.

### 3. Mirror in `@moq/net`

- In `js/net/src/ietf/subscriber.ts:1521-1551`, check `end.object === WHOLE_GROUP` on drafts 20/22, giving `whole = true` and `bound = undefined`. Keep draft-18 Object 0 and draft-23 Largest handling distinct. Preserve range checks. Remove the `bound > Number.MAX_SAFE_INTEGER` rejection and the `Number(bound)` conversion at line 1557. Change the `RangeFetch.bound` field and constructor input in `js/net/src/ietf/range.ts` to `bigint | undefined`. Compare bounds as bigints while retaining the existing frame ID checks.
- In `RangeFetch.receive` (`range.ts:143-173`), use an internal `FillGroups` skip hook in `js/net/src/fill.ts` for `EndOfRange.NonExistent`. Skip earlier covered groups and include the new marker group only for `at === WHOLE_GROUP`, never based on `this.bound`. Refuse a partial marker group. Match the Rust behavior for unknown ranges, EOF and groups already being written.
- Carry `groupGap` through `FetchFrame`, `FetchedObject` and `decodeFetchObject` (`js/net/src/ietf/object.ts:506-538, 680-717`). Send it on Object 0 in `#writeFetchGroup` and apply it via `skipPrior` in both the joining reader (`subscriber.ts:2532-2540`) and `RangeFetch.receive`. Preserve it when forwarding subgroup streams.
- Keep `js/net/src/ietf/fetch_serve.ts:252-262` unchanged. After `#writeFetchGroup` and before stream close (`js/net/src/ietf/publisher.ts:2079-2093`), mirror the Rust draft-18 and draft-23 rules with `FetchWriter.missing`. Use `WHOLE_GROUP` for a whole end and `asked.object - 1n` for a bounded end.

### 4. Verification

Reproduce in Rust integration tests and `rs/moq-net/src/ietf/publisher/range_fetch_tests.rs`, and in `js/net/src/ietf/fetch_range.test.ts`.

- Publish a finished timed track with unlimited retention. Use 5 groups at `60000, 60200, 60400, 60600, 60800 ms` and 200 groups at 200 ms intervals. Read ascending `Range::ALL` through a cold relay on `moq-transport-18` and `moq-transport-23`, with `moq-lite-07` as control. Assert every group arrives in order without gaps. Exercise draft 23 with no earlier skip too.
- Warm a two-hop `moq-transport-22` relay only with `Start::LATEST`. Verify the join-fill Object 0 gap reaches the relay and a subsequent history read delivers every group without relying on the Step 2 publisher.
- For both Rust and JS, script draft-20/22 `FETCH_OK.end_location.object = WHOLE_GROUP` followed by `EndOfRange(WHOLE_GROUP)`. Verify the session stays open and the relay records the final skip. Check a large finite bound stays precise and a marker through `(G, 5)` cannot skip a group with later timed Object IDs, even when the inclusive answer ends at 5.
- Keep a publisher request open without declaring a skip for an outstanding group at `60700 ms`. Assert the FETCH waits and delivers that group when written. Separately check bare EOF, `END_OF_UNKNOWN_RANGE` and a truncated answer never turn into skips.
- Check both publishers against released peers or their pinned decoders. On drafts 20/22 verify the sparse answer to `@moq/net@0.22.3` still names the actual last group, its exclusive bound fits `Number.MAX_SAFE_INTEGER`, and the session stays open. On draft 18 verify the JS Object 0 answer and that `moq-net@0.22.6` receives all of `0..=7` when `8..=9` are skipped, 10 exists and the request ends at 9.
- Run `just test interop --all`, `just test wire-compat`, `just ci` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: reuse `END_OF_NON_EXISTENT_RANGE` (`0x8C`), `PRIOR_GROUP_ID_GAP` (`0x3C`) and `WHOLE_GROUP` on existing IETF FETCH messages. No `moq-lite` changes.

## Related

- [#14397](https://github.com/moq-dev/moq/issues/14397) - the full cold-relay fix requires Step 2
- [/quest/0.22.x/ietf-draft22-sparse-fetch-tail-publish.md](/quest/0.22.x/ietf-draft22-sparse-fetch-tail-publish.md) - enable draft-20/22 publishers after the JS release
- [/quest/0.22.0/history-after-live-edge-read.md](/quest/0.22.0/history-after-live-edge-read.md) - independent ended-track history floor
- [#11602](https://github.com/moq-dev/moq/pull/11602) - timed ends touching the same publisher paths
- [#14384](https://github.com/moq-dev/moq/pull/14384) - MPEG-TS export work that surfaced the sparse FETCH issue
- [#12725](https://github.com/moq-dev/moq/pull/12725) - relay range FETCH upstream source
