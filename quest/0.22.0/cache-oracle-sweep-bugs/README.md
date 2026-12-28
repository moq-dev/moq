# [S] Clear moq-net cache-oracle sweep bugs and verify multi-seed sweeps

## Goal

Fix every product bug surfaced by the cache-oracle random sweeps in
[#14329](https://github.com/moq-dev/moq/issues/14329),
[#14330](https://github.com/moq-dev/moq/issues/14330),
[#14365](https://github.com/moq-dev/moq/issues/14365),
[#14368](https://github.com/moq-dev/moq/issues/14368),
[#14417](https://github.com/moq-dev/moq/issues/14417),
[#14418](https://github.com/moq-dev/moq/issues/14418),
[#14470](https://github.com/moq-dev/moq/issues/14470),
[#14507](https://github.com/moq-dev/moq/issues/14507), and
[#14610](https://github.com/moq-dev/moq/issues/14610), pin each shrunk script
under `vectors/cache-oracle/cases/` with no `KNOWN` exemption, and run a final
multi-seed verification sweep once all twelve child quests land so all four
independent vectors from [#14365](https://github.com/moq-dev/moq/issues/14365)
and all three independent oracle rules from
[#14610](https://github.com/moq-dev/moq/issues/14610) pass together on the
same head before closing them.

Boundaries and non-goals:

- Separate from the earlier cache-oracle regressions, [#14198](https://github.com/moq-dev/moq/issues/14198)–[#14203](https://github.com/moq-dev/moq/issues/14203)
  and [#14261](https://github.com/moq-dev/moq/issues/14261), which [#14304](https://github.com/moq-dev/moq/pull/14304)
  and [#14336](https://github.com/moq-dev/moq/pull/14336) fix, but for #14261: a relay that
  dropped an idle track copy judges the next one by its own arrivals.
- Changing the random sweep harness to continue past the first minimized failure
  is out of scope for these product fixes; file a separate harness issue if
  needed.
- No public API or wire-format changes (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).

## Plan

The nine issues span twelve independent child quests. Completed quests link
to their merged PRs.

1. [warm-relay-live-loses-held-group](https://github.com/moq-dev/moq/pull/14471)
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
6. warm-relay-aborted-successor-history
   (`[M]`, closes [#14418](https://github.com/moq-dev/moq/issues/14418)): warm
   relay holding group `0` failing to send a start or deliver group `0` to a
   live-with-history read after successor group `2000` aborts (`Rule::Owed`).
7. [unresolved-history-stalls-exact-fetch](https://github.com/moq-dev/moq/pull/14564)
   (`[M]`, closes [#14417](https://github.com/moq-dev/moq/issues/14417)): an
   unresolved history time start reopening an unrelated stale verdict and
   stalling an exact fetch.
8. [ended-copy-edge-malformed-track](https://github.com/moq-dev/moq/pull/14557)
   (`[M]`, closes [#14470](https://github.com/moq-dev/moq/issues/14470)): ended
   relay copy that never learned the largest reporting its track empty, so the
   warm relay below it dropped group `0` with `Stream(MalformedTrack)`
   (`Rule::Owed`).
9. [empty-cache-group-not-found](https://github.com/moq-dev/moq/pull/14572)
   (`[M]`, [#14507](https://github.com/moq-dev/moq/issues/14507)): after
   [#14499](https://github.com/moq-dev/moq/pull/14499) fixed the hang, a
   bounded read through three zero-capacity relays can still receive group
   `16` empty and then `NotFound` (`Rule::Owed`). Check the original script's
   unanswered `Fetch 48` alongside it.
10. [warm-relay-widened-live-reset-owed](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-widened-live-reset-owed.md)
    (`[M]`, `Rule::Owed` of [#14610](https://github.com/moq-dev/moq/issues/14610)):
    a live reader with a 1 s `max_age` at a warm relay holding open group `0`
    gets one frame of group `0`, a reset as `Old`, and never gets group `0`
    whole after lifting `max_age` with `widen: true`.
11. [warm-relay-narrower-old-verdict](https://github.com/moq-dev/moq/pull/14662)
    (`[S]`, `Rule::Old` of [#14610](https://github.com/moq-dev/moq/issues/14610)):
    two live readers with 1 s and 3 s `max_age` on a `0 s` track result in the
    3 s reader receiving `SUBSCRIBE_OLD` naming a 1 s `max_age` for groups `0`
    and `2000`.
12. [warm-relay-chain-expired-after-vanish](https://github.com/moq-dev/moq/pull/14664)
    (`[M]`, `Rule::Expired` of [#14610](https://github.com/moq-dev/moq/issues/14610)):
    on a `0 s` `max_age` track whose publisher vanishes, a bounded read at time
    `5` through three relays still receives group `0`, which a cold relay
    refuses. The relays were right: the oracle dated each arrival by the step it
    came in, not by the wire.

The per-range completeness check from
[#14377](https://github.com/moq-dev/moq/pull/14377) exposed the two history
failures. All three wave-3 quests (10–12) from
[#14610](https://github.com/moq-dev/moq/issues/14610) can proceed in parallel
on `main` as independent oracle violations until a shared invariant is proven.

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

### Final task (this epic README, after all twelve children land)

[PR #14463](https://github.com/moq-dev/moq/pull/14463) covers sub-case 4 and
[PR #14499](https://github.com/moq-dev/moq/pull/14499) covers sub-cases 1–3 of
[#14365](https://github.com/moq-dev/moq/issues/14365), and children 10–12 cover
the three independent rules of
[#14610](https://github.com/moq-dev/moq/issues/14610). This epic closes both
issues only after every pinned vector passes together on the same head.

1. Make the merge gate replay the pinned corpus with more than one seed: default
   FIFO plus a second schedule and seed. `found_bugs_stay_fixed` already honors
   `KIO_SIM_SEED`, and [PR #14647](https://github.com/moq-dev/moq/pull/14647)
   makes nightly's `test/cache-oracle.sh` replay it under the random/probe
   schedule for seeds `206`, `1759502628`, and `$MOQ_CACHE_SEED`.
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
   - `MOQ_CACHE_SEED=102 MOQ_CACHE_CASES=250 just test cache-oracle`
   - `MOQ_CACHE_SEED=104 MOQ_CACHE_CASES=250 just test cache-oracle`
   - `MOQ_CACHE_SEED=203 MOQ_CACHE_CASES=1000 just test cache-oracle`
   - `MOQ_CACHE_SEED=204 MOQ_CACHE_CASES=1000 just test cache-oracle`
   - `MOQ_CACHE_SEED=206 MOQ_CACHE_CASES=1000 just test cache-oracle`
   `KNOWN` is empty, so `sweep` tolerates no broken rule and fails at the first
   script that breaks one. Replay each script it shrinks to on the base commit
   to tell a regression from an older bug. File separate issues for any newly
   uncovered product bugs rather than adding `KNOWN` entries.

A first pass on `main` at 6e1426bebb found bugs no child above covers, so steps 2
and 4 fail until they are fixed:

- [#14658](https://github.com/moq-dev/moq/issues/14658): step 2 fails under seed
  `1759502628`, on a lost publisher wakeup in `front_untells_copy`.
- [#14659](https://github.com/moq-dev/moq/issues/14659),
  [#14660](https://github.com/moq-dev/moq/issues/14660), and
  [#14661](https://github.com/moq-dev/moq/issues/14661): sweeps in step 4 break
  `Rule::Ended` and `Rule::Owed`.
- [#14495](https://github.com/moq-dev/moq/issues/14495): sweeps in step 4 also
  break `Rule::Old` before the max age has passed.

## Closes

- [#14365](https://github.com/moq-dev/moq/issues/14365)
- [#14610](https://github.com/moq-dev/moq/issues/14610)
