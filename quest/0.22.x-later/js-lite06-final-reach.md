# [XS] Land JS lite-06 final_reach narrowing fix

## Goal

Mirror Rust's `final_reach` narrowing fix in `js/net/src/lite/publisher.ts` (reverted from [moq-dev/moq#10867](https://github.com/moq-dev/moq/pull/10867)) so narrowing a `moq-lite-05/06` budget no longer blocks a later widening in JS, under an explicit maintainer exception to `AGENTS.md`'s cache rule for mixed `lite-06` upstream / `lite-07` downstream widenings. Non-goals: adding a re-SUBSCRIBE bridge for mixed `lite-06 -> lite-07` warm relays (closed in [moq-dev/moq#10929](https://github.com/moq-dev/moq/issues/10929)).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10929](https://github.com/moq-dev/moq/issues/10929)): ✅ close `#10929` and grant an explicit exception to `AGENTS.md`'s cache-transparency rule for mixed `moq-lite-06` upstream / `moq-lite-07` downstream budget widenings, planning this quest to land the remaining JS `#10296` item 1 narrowing fix alone (rejected: re-SUBSCRIBING on `lite-06` budget widening, which adds a temporary upstream-resubscribe bridge in both Rust and JS for an older draft; holding joins until the first re-offered group arrives). Do not re-add a mixed-version `lite-06 -> lite-07` widening bridge when reviewing or implementing this quest.

- Re-apply the reverted JS `finalReach` commit from [moq-dev/moq#10867](https://github.com/moq-dev/moq/pull/10867) in `js/net/src/lite/publisher.ts`.
- Add a paused-clock JS regression test showing narrowing a `lite-05/06` budget no longer blocks a later widening.
- Update or remove the mixed `lite-06` upstream / `lite-07` downstream warm-relay widening test in `js/net/src/lite/drop_record.test.ts:507` (which only passed before because the unfixed publisher emitted a false final DROP), citing [moq-dev/moq#10929](https://github.com/moq-dev/moq/issues/10929) and this recorded exception so later reviewers do not flag it as a regression.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10867](https://github.com/moq-dev/moq/pull/10867) lands the Rust half of the `lite-05/06` `name_history` fixes. Check: PR #10867 is merged.
