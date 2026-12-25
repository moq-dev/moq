# [M] Replay moq-net cache-oracle cases against the @moq/net reader

## Goal

Replay every reader-applicable fixed cache-oracle regression case from `vectors/cache-oracle/cases/` (landed by [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md)) against `@moq/net`'s publisher and subscriber over its mock transport and manual clock (modeling `Drain` as a two-route switch), document every excluded relay-only case with a reason, check reader lawfulness against what was published, and fix the JS `#backfillGaps` bounded-read hang if still present.

Non-goals: adding a JS random case generator, warm-vs-cold relay cache comparison, relay cache eviction testing, or porting the full 723-line Rust relay oracle (`check.rs`).

## Plan

Imported 2026-12-22 from [#13154](https://github.com/moq-dev/moq/issues/13154).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13154](https://github.com/moq-dev/moq/issues/13154)): ✅ reduced replay (`[M]`): move the fixed oracle cases to `vectors/`, model `Drain` as a two-route switch (4 of the 7 likeliest reader cases use `Drain`), list each excluded case with a reason, port only the reader lawfulness rules (not the full 723-line relay oracle), and fix the JS `#backfillGaps` hang if still present since [#12828](https://github.com/moq-dev/moq/pull/12828) edits no `js/` files (rejected: full oracle port `[L]`; hand-checking only 7 cases `[S]`; closing for the `0.23` rust2-wasm cutover).

Decided 2026-12-24 (maintainer, `/quest-plan` agent-DX audit): ✅ promoted from `0.24` to `0.22.0` alongside [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) and [moq-net-resume-reader](/quest/0.22.0/moq-net-resume-reader.md), and replaced the dead `## Waiting` entry on closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) with `## Required` on [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) (rejected: leaving in `0.24` with a closed PR wait).

Verified locations on `origin/main` and historical source PR [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) (closed; replaced by [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md)):

- `js/net/src/resume.model.test.ts` replays shared JSON vectors from `vectors/resume-model/regressions.json` over `@moq/clock/test`'s `Manual` clock, `OriginProducer`, and `WireRoute` (`js/net/src/hop.ts`).
- `js/net/src/resume.ts:1532-1623` implements `#backfillGaps(delivered)`. Verify whether the bounded-read hang after a route change (where all groups in the bounded read were handed out and `#backfillGaps` still asks past the read's own end) remains on `main` once [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) lands.
- Closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) originally defined the 48 fixed JSON cases under `rs/moq-net/tests/integration/cache_oracle/cases/` (including the 7 priority reader cases from [#13154](https://github.com/moq-dev/moq/issues/13154): `folded_drop_untold`, `unasked_verdict`, `untold_below_start`, `folded_stale_untold`, `passed_run_owed_to_waiting_range`, `backfill_verdicts_after_handover`, `backfill_places_time`), using `Step` variants in `script.rs` (`Append`, `Insert`, `Write`, `End`, `Finish`, `Vanish`, `Read`, `Update`, `Cancel`, `Evict`, `Drain`).

Implementation steps:

1. Read the shared fixed oracle case JSON files from `vectors/cache-oracle/cases/` landed by [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) (or move them into `vectors/cache-oracle/cases/` and update Rust's `cache_oracle` loader if they landed under `rs/moq-net/`, salvaging any missing priority cases from closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) so there is one source of truth).
2. Add a Bun replay test in `js/net/` (alongside `js/net/src/resume.model.test.ts`) that loads every JSON case from `vectors/`, plays all reader-applicable cases against `@moq/net`'s publisher and subscriber over its mock transport/routes and manual clock, and models `Step::Drain` as a two-route switch so the 4 of 7 priority cases that use `Drain` are covered.
3. Maintain an explicit checked map of excluded relay-only cases (for example cases exercising `Step::Evict` or relay-only cache capacity behavior) with a clear reason for each entry; fail the test if a case in `vectors/` is neither replayed nor listed with a reason.
4. Port only the reader lawfulness rules (matching the reader subset of Rust's `check::lawful`: delivered bytes match what was published under each identity, no invented groups/skips/ends, monotonic ordered delivery, accounted drops/gaps, bounded-read completion, and lawful terminal states), leaving out warm/cold relay equivalence and relay eviction rules.
5. Fix any reader bugs exposed by the replay, including the `#backfillGaps` bounded-read hang in `js/net/src/resume.ts` if still present.

Verification:

- Run both the new `@moq/net` Bun replay test suite and Rust's `cache_oracle` suite against the shared `vectors/` directory.
- Prove the replay catches real regressions by verifying it fails against a deliberately broken `@moq/net` reader variant (before dropping the scratch break).
- Add a focused regression test for the `#backfillGaps` bounded-read hang after a route change.

Public API: none. Wire: none.

## Required

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - lands the cache oracle harness and its fixed regression cases to share under `vectors/`

## Closes

- [#13154](https://github.com/moq-dev/moq/issues/13154)

## Related

- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - future `0.23` retirement of hand-written `js/net`; this replay protects `0.22.x` JS readers until then
- [moq-dev/moq#13110](https://github.com/moq-dev/moq/pull/13110) - fixes lite-07 subscription proof-loss retry across `moq-net` and `@moq/net`
