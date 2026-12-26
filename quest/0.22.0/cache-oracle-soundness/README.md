# [L] Make the cache oracle reject wrong answers

## Goal

Repair every confirmed soundness defect in
`rs/moq-net/tests/integration/cache_oracle/` so a wrong answer or verdict is
reported by the oracle instead of being silently accepted. Add synthetic
regressions for each oracle check and verify the repaired oracle with
multi-seed `just test cache-oracle` runs. If a stricter check exposes a real
product bug, file that bug as its own issue and quest, keeping the oracle
strict rather than adding an unexplained `KNOWN` exception.

This is test-only work. It has no public API or wire-format changes. Product
fixes already planned under
[/quest/0.22.0/cache-oracle-bugs/README.md](/quest/0.22.0/cache-oracle-bugs/README.md)
remain separate.

## Plan

The seven defects in issue [#14254](https://github.com/moq-dev/moq/issues/14254)
are all still represented on the current `main` base at the following sites.

- `check.rs:354-360` makes `Asked::follows` treat a widen accepted only by the
  direct or cold view as a feed for the warm relay. `Report::fed` at
  `check.rs:739-745` then lets that stale warm copy pass its age checks.
- `check.rs:424-434` returns from `complete` for every `Request::Fetch`, so a
  racing fetch that gets no group is never held to `Rule::Owed`.
- `check.rs:435-438` computes one narrowest age budget for all subscription
  ranges, and `check.rs:485-487` applies it to each group. A bounded live range
  can therefore excuse a missing group in a separate history range.
- `check.rs:505-512` disables the `once` state for every exchange with any
  retired range. Duplicate `DROP` or `OLD` verdicts sent before that retirement
  are consequently ignored by `check.rs:524-527`.
- `check.rs:512-515` ignores every `Verdict::Start`, including a second start
  for the same range ID.
- `check.rs:525-537` judges `SUBSCRIBE_OLD` with
  `Report::superseded` (`check.rs:698-710`) at the end of the script. The same
  end-of-script age can excuse a missing group at `check.rs:485-487`, even when
  the verdict was sent while the group was fresh.
- `mod.rs:229-270` only checks a saved case under its default schedule, and
  `mod.rs:253-254` always removes `Rule::Woken` from the fixed-case comparison.
  The probe-only lost-wakeup path therefore cannot detect that a `KNOWN` entry
  became stale. #14272 already removed the now-fixed
  `lookup_beside_a_live_join` entry, so the regression must cover the harness
  rule without reintroducing that product case.

Merged #14229 only removed a fixed max-age product case from `KNOWN`. Merged
#14272 fixed the unplaced-read product paths and removed their `KNOWN` entries.
Neither change repairs the seven oracle checks above. The replay-divergence
guard in `mod.rs:151-156` is already present and is outside this plan.

The work is split into two independently landable focused children. Each child
keeps the oracle strict and adds synthetic bad traces that assert the relevant
`Rule`. The completeness child owns the per-range completeness age boundary.
The verdict child owns the independent point-in-time `OLD` predicate and the
fixed-case expectation harness, so the two children do not redefine one
another's exemption.

1. [complete-and-following](/quest/0.22.0/cache-oracle-soundness/complete-and-following.md)
   (`[M]`) repairs topology-specific feed accounting and completeness for
   fetches, live ranges, history ranges, and widens.
2. [verdict-accounting](/quest/0.22.0/cache-oracle-soundness/verdict-accounting.md)
   (`[M]`) preserves range generations, rejects duplicate starts and given-up
   spans, validates `OLD` against state at the verdict's send time, and keeps
   fixed-case `Rule::Woken` expectations observable. The probe-only check is a
   synthetic harness regression because #14272 removed the only fixed product
   vector that needed a probe replay.

For every child, a newly surfaced product failure gets a separate issue and
quest before it can be listed in `KNOWN`. The corresponding vector remains a
strict oracle failure until that product issue is explicitly tracked. Run
the exact normal sweep
`KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 just test cache-oracle`, the probe sweep
with `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`, and the saved-vector check with
`env -u KIO_SIM_SCHEDULE -u KIO_SIM_PROBE just rs test -P sweep --success-output final -p moq-net --release --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`.
Repeat the two sweeps with several explicit `MOQ_CACHE_SEED` values. Run the
saved-vector check once because it uses the fixed replay seed. Compare the
`known bugs broke` counts with the base commit at the same seeds. Any new
`Rule::Owed` or `Rule::Expired` breach is triaged as a product issue before a
clean result is claimed, even when the existing tolerance would let a sweep
pass. If a new vector is saved for a tracked product issue, run the JS replay
(`js/net/src/cache-oracle.replay.test.ts`) too and classify its eviction path
there before adding a `KNOWN` entry.

## Closes

- [#14254](https://github.com/moq-dev/moq/issues/14254)

## Related

- [/quest/0.22.0/cache-oracle-bugs/README.md](/quest/0.22.0/cache-oracle-bugs/README.md)
  - separate product regressions found by the cache oracle
- [#14144](https://github.com/moq-dev/moq/pull/14144)
  - introduced the cache oracle and its original review findings
- [#14297](https://github.com/moq-dev/moq/pull/14297)
  - open product fix touching the same oracle files for widened max-age cases
- [/quest/0.22.0/reopen-folded-old-groups.md](/quest/0.22.0/reopen-folded-old-groups.md)
  - owns the existing widened-OLD product failures. Keep those listed
    `KNOWN` cases and their exceptions until that product quest lands, and
    triage any additional breach separately.
