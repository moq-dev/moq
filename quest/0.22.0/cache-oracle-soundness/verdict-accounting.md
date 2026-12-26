# [M] Make verdict checks ordered and time-aware

## Goal

Make the cache oracle reject duplicate starts, duplicate given-up spans, and
premature `SUBSCRIBE_OLD` verdicts even when a subscription is retuned or the
script continues long enough for the same group to become old later.

## Plan

- Preserve the ordered subscription/update and answer events in the test-only
  wire record instead of collapsing an exchange to one `retired` boolean. Name
  `rs/moq-net/tests/integration/support/mock.rs` explicitly in this work. Its
  bidi write logs must retain simulated send instants and the cross-direction
  event order. Track each range's bounds and generations so a retirement may
  reopen only starts no live range still covers. Duplicate `DROP`/`OLD`
  verdicts sent before retirement, or for a span still covered by another
  range, remain a `Rule::Named` breach.
- Track each `SUBSCRIBE_START` range ID per exchange and report a second start
  for the same ID with `Rule::Named`, including when the reader then fails and
  receives no groups.
- Record the simulated send instant for each decoded answer event. Check every
  `SUBSCRIBE_OLD` against the groups and successor state visible at that
  instant with an `OLD`-specific predicate. A later script wait must not
  validate an earlier premature verdict. The completeness child keeps its
  separate per-range age predicate for missing groups with no verdict.
- Add synthetic exchange/report unit tests for a duplicate span before
  retirement, a legitimate re-open after retirement, duplicate `START` IDs on
  an otherwise empty/erroring read, and an `OLD` sent before its max age. Assert
  `Rule::Named` or `Rule::Old` directly.
- Refactor the fixed-case expectation comparison in `mod.rs` into a helper,
  remove the blanket `Rule::Woken` omission, and add a synthetic probe-only
  harness test with an expected `Rule::Woken` and an empty observed set. Do not
  add per-case environment mutation or a new `kio` API while no probe-only
  `KNOWN` vector remains after #14272.
- Run the exact normal and probe sweeps
  `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 just test cache-oracle` and
  `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just test cache-oracle`, plus
  `env -u KIO_SIM_SCHEDULE -u KIO_SIM_PROBE just rs test -P sweep --success-output final -p moq-net --release --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'` once because it uses the fixed replay seed. Repeat the two sweeps with several explicit seeds. Compare `known bugs broke` counts to base and inspect every new `Rule::Owed` or `Rule::Expired` breach. Run the JS replay for any newly saved product vector. Separate newly exposed product behavior into a filed issue and quest while keeping the oracle assertion enabled.

## Related

- [/quest/0.22.0/cache-oracle-soundness/README.md](/quest/0.22.0/cache-oracle-soundness/README.md)
- [#14144](https://github.com/moq-dev/moq/pull/14144)
  - original wire-recording implementation and review context
- [/quest/0.22.0/reopen-folded-old-groups.md](/quest/0.22.0/reopen-folded-old-groups.md)
  - owns the existing widened-OLD product failures that the completeness
    check must continue to classify explicitly
