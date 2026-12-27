# [XS] Clear moq-net cache-oracle sweep bugs and verify multi-seed sweeps

## Goal

Fix every product bug surfaced by the cache-oracle random sweeps in
[#14329](https://github.com/moq-dev/moq/issues/14329),
[#14330](https://github.com/moq-dev/moq/issues/14330),
[#14365](https://github.com/moq-dev/moq/issues/14365),
[#14368](https://github.com/moq-dev/moq/issues/14368),
[#14417](https://github.com/moq-dev/moq/issues/14417),
[#14418](https://github.com/moq-dev/moq/issues/14418),
[#14470](https://github.com/moq-dev/moq/issues/14470), and
[#14507](https://github.com/moq-dev/moq/issues/14507), pin each shrunk script
under `vectors/cache-oracle/cases/` with no `KNOWN` exemption, and run a final
multi-seed verification sweep once all nine child quests land so all four
independent vectors from [#14365](https://github.com/moq-dev/moq/issues/14365)
pass together on the same head before closing it.

Boundaries and non-goals:

- Separate from
  [/quest/0.22.0/cache-oracle-bugs/README.md](/quest/0.22.0/cache-oracle-bugs/README.md),
  whose Goal is bounded to [#14198](https://github.com/moq-dev/moq/issues/14198)–[#14203](https://github.com/moq-dev/moq/issues/14203)
  and [#14261](https://github.com/moq-dev/moq/issues/14261).
- Changing the random sweep harness to continue past the first minimized failure
  is out of scope for these product fixes; file a separate harness issue if
  needed.
- No public API or wire-format changes (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).

## Plan

The eight issues span nine independent child quests. Completed quests link
to their merged PRs.

1. [warm-relay-live-loses-held-group](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-live-loses-held-group.md)
   (`[M]`, closes [#14329](https://github.com/moq-dev/moq/issues/14329)): live
   reads at a warm relay losing held groups (`Rule::Lost`, suspected regression
   from [#14272](https://github.com/moq-dev/moq/pull/14272)).
2. [full-cache-relay-spin](https://github.com/moq-dev/moq/pull/14462)
   (`[M]`, closes [#14330](https://github.com/moq-dev/moq/issues/14330)): full
   cache relay livelock spinning 32,768 polls with zero simulated time passing.
3. [publisher-run-lost-wakeup](https://github.com/moq-dev/moq/pull/14463)
   (`[S]`, sub-case 4 of [#14365](https://github.com/moq-dev/moq/issues/14365)):
   lost publisher wakeup after eviction at `capacity = 0`.
4. [warm-relay-empty-cache-hangs](https://github.com/moq-dev/moq/pull/14499)
   (`[M]`, sub-cases 1–3 of [#14365](https://github.com/moq-dev/moq/issues/14365)):
   verifying sub-case 1 against landed
   [#14304](https://github.com/moq-dev/moq/pull/14304) and fixing the warm-relay
   empty-cache live-join hang and `capacity = 0` `Oldest` read.
5. [relay-invented-skip](https://github.com/moq-dev/moq/pull/14483)
   (`[M]`, closes [#14368](https://github.com/moq-dev/moq/issues/14368)): relay
   reporting `SUBSCRIBE_SKIP` for keys no publisher skipped (`Rule::Skipped`).
6. [warm-relay-aborted-successor-history](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-aborted-successor-history.md)
   (`[M]`, closes [#14418](https://github.com/moq-dev/moq/issues/14418)): warm
   relay holding group `0` failing to send a start or deliver group `0` to a
   live-with-history read after successor group `2000` aborts (`Rule::Owed`).
7. [unresolved-history-stalls-exact-fetch](/quest/0.22.0/cache-oracle-sweep-bugs/unresolved-history-stalls-exact-fetch.md)
   (`[M]`, closes [#14417](https://github.com/moq-dev/moq/issues/14417)): an
   unresolved history range (`6700`) on a downstream relay stalling an
   independent exact `Fetch` of held group `2000` on a two-relay warm path
   (`Rule::Owed`).
8. [ended-copy-edge-malformed-track](/quest/0.22.0/cache-oracle-sweep-bugs/ended-copy-edge-malformed-track.md)
   (`[M]`, closes [#14470](https://github.com/moq-dev/moq/issues/14470)): idle
   warm relay copy losing group `0` with `Stream(MalformedTrack)` on
   `vectors/cache-oracle/cases/ended_copy_edge.json` under seed `206`
   (`KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`) after receiving `END(73)`,
   `START(0)`, `SKIP(1..6)` (`Rule::Owed`).
9. [empty-cache-group-not-found](/quest/0.22.0/cache-oracle-sweep-bugs/empty-cache-group-not-found.md)
   (`[M]`, [#14507](https://github.com/moq-dev/moq/issues/14507)): after
   [#14499](https://github.com/moq-dev/moq/pull/14499) fixed the hang, a
   bounded read through three zero-capacity relays can still receive group
   `16` empty and then `NotFound` (`Rule::Owed`). Check the original script's
   unanswered `Fetch 48` alongside it.

The per-range completeness check from
[#14377](https://github.com/moq-dev/moq/pull/14377) exposed the two history
failures. All three wave-2 quests can proceed independently on `main`.

Every child pins its shrunk script(s) under `vectors/cache-oracle/cases/` with
no `KNOWN` entry in `rs/moq-net/tests/integration/cache_oracle/mod.rs` and
checks JavaScript parity across `js/net/src/track.ts`,
`js/net/src/lite/subscriber.ts`, and `js/net/src/lite/publisher.ts` (syncing
both sides in the same PR per `AGENTS.md` when the logic is mirrored). Note
that `js/net/src/cache-oracle.replay.test.ts:1-2` replaces the relay chain with
one publisher over one or two links (omitting `relays` and `capacity`), so
passing the replay alone does not prove `@moq/net` is unaffected; inspect the
mirrored JS code directly (and add a focused JS test when the path exists)
before concluding JS is unaffected.

`just ci` runs `found_bugs_stay_fixed` only under default FIFO/seed-6 without
`KIO_SIM_PROBE`, and `test/cache-oracle.sh` selects only `cache_oracle::a_*`.
Pair each schedule-dependent vector with a focused deterministic Rust test
that runs in normal `just ci`. [PR #14463](https://github.com/moq-dev/moq/pull/14463)
also makes `found_bugs_stay_fixed` honor `KIO_SIM_SEED`.

### Final task (this epic README, after all nine children land)

[PR #14463](https://github.com/moq-dev/moq/pull/14463) covers sub-case 4 and
[PR #14499](https://github.com/moq-dev/moq/pull/14499) covers sub-cases 1–3. This epic closes
[#14365](https://github.com/moq-dev/moq/issues/14365) only after all four
independent vectors pass together on the same head.

1. Verify `found_bugs_stay_fixed` honors `env("KIO_SIM_SEED", SEED)` and update
   `test/cache-oracle.sh` to replay `found_bugs_stay_fixed` under the nightly
   random/probe schedule for both the pinned regression seeds (`206` and
   `1759502628`) and the nightly random seed (`KIO_SIM_SEED="$MOQ_CACHE_SEED"`),
   so nightly both guards the known failing interleavings and explores fresh
   schedules alongside the focused Rust tests in `just ci`.
2. Verify `found_bugs_stay_fixed` passes twice in fresh processes with all
   pinned vectors from this epic present and no `KNOWN` exemptions added for
   them:
   - `env -u KIO_SIM_SEED -u KIO_SIM_SCHEDULE -u KIO_SIM_PROBE just rs test -P sweep --success-output final -p moq-net --release --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
   - `KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just rs test -P sweep --success-output final -p moq-net --release --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
   - `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just rs test -P sweep --success-output final -p moq-net --release --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
3. Run JS replays (`just js fast net cache-oracle.replay`) and verify all pinned
   vectors pass.
4. Run multi-seed cache-oracle sweeps once per seed (`MOQ_CACHE_SEED` parses a
   single `u64`) under both `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0` and
   `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`:
   - `MOQ_CACHE_SEED=6 MOQ_CACHE_CASES=250 just test cache-oracle`
   - `MOQ_CACHE_SEED=17 MOQ_CACHE_CASES=250 just test cache-oracle`
   - `MOQ_CACHE_SEED=42 MOQ_CACHE_CASES=250 just test cache-oracle`
   - `MOQ_CACHE_SEED=203 MOQ_CACHE_CASES=1000 just test cache-oracle`
   - `MOQ_CACHE_SEED=204 MOQ_CACHE_CASES=1000 just test cache-oracle`
   - `MOQ_CACHE_SEED=206 MOQ_CACHE_CASES=1000 just test cache-oracle`
   Compare the printed `known bugs broke` counts against the base commit at the
   same seeds and case counts (since `sweep` tolerates rules listed in `KNOWN`
   such as `Owed` and `Waiting` up to the threshold and still exits 0). File
   separate issues for any newly uncovered product bugs rather than adding
   `KNOWN` entries.

## Closes

- [#14365](https://github.com/moq-dev/moq/issues/14365)

## Related

- [/quest/0.22.0/cache-oracle-bugs/README.md](/quest/0.22.0/cache-oracle-bugs/README.md) - earlier cache-oracle regressions (#14198–#14203, #14261)
