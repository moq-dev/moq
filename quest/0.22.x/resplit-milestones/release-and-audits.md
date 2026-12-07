# [M] Re-split legacy release epic, recurring audits, and cut-gated quests

## Goal

Once the `0.22.0` cut PR merges and removes `/quest/m3/release/cut.md`, every
remaining quest in `quest/m3/release/`, all nine `quest/m3/audit-*.md` quests,
and any legacy quests blocked solely on `cut.md` are moved to the versioned
milestones, and the recurring on-demand cut (`/quest/0.22.x/release/cut.md`)
and `0.23.0` cycle cut (`/quest/0.24.0/cut-0.23.0.md`) carry updated
versioned-milestone recurrence rules.

## Plan

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

Once [moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802) merges:
1. **Release epic (`quest/m3/release/`):**
   - Move `0.22.0` post-publication proofs and adoption quests (`assets-release`,
     `cpp-release`, `dart-publish`, `demos-deploy`, `doc-markdown`,
     `moq-sh-deploy`, `qmux-js-retire`, `qmux-rs-retire`,
     `relay-loader-adoption`, `retired-names`, `runner-client-bump`,
     `smoke-bindings-rename`, plus `README.md`) into `quest/0.22.x/release/`.
   - Move `c-retire.md` to `quest/0.23.0/` (breaking retirement of `libmoq`).
   - Move `c-publish.md` to `quest/0.24.0/` requiring
     `/quest/0.24.0/cut-0.23.0.md` (verifies artifacts `0.23.0` will publish,
     so it never sits inside `0.23.0` or blocks the cut that publishes them).
2. **Recurring cut quests:**
   - Ensure `/quest/0.22.x/release/cut.md` exists as the recurring on-demand
     `additive` patch (or optional mid-cycle `api`) cut with `## Waiting` for
     the maintainer's cut instruction.
   - Ensure `/quest/0.24.0/cut-0.23.0.md` exists as the `0.23.0` cycle cut
     requiring `/quest/0.23.0/README.md` and `/quest/0.23.0-wire/README.md`
     (once populated; or note if `0.23.0`/`0.23.0-wire` still wait on another
     batch) and rewrite its post-cut milestone instructions so future cuts
     create `0.23.x` / `0.23.x-later` / `0.24.0-wire` / `0.25.0` and retire
     finished version directories with `quest rm` instead of shifting `m1`-`m5`.
3. **Recurring audits (`quest/m3/audit-*.md`):**
   - Move `audit-code.md`, `audit-cost.md`, `audit-deps.md`, `audit-docs.md`,
     `audit-instructions.md`, `audit-interop.md`, `audit-perf.md`,
     `audit-tests.md`, and `audit-tree.md` into `quest/0.22.x-later/` (and
     update each quest's next-run recurrence to `quest/0.24.0/` gated on
     `/quest/0.24.0/cut-0.23.0.md`).
4. **Cut-gated quests:**
   - Move any unclaimed quests whose only prior blocker was
     `/quest/m3/release/cut.md` (`ffi-exporter.md`, `c/`, `cpp-ffi-reuse.md`,
     `crates-trusted-publisher.md`, `moq-wire-crate.md`, `kixel-net/`) into
     their target versioned milestones (`0.22.x`, `0.23.0`, or `0.23.0-wire`).
5. Move with `quest mv` and verify with `quest check` and `just check`.

## Waiting

- moq-dev/moq: [the 0.22.0 release cut PR](https://github.com/moq-dev/moq/pull/10802) merges and removes `/quest/m3/release/cut.md`. Check with `gh pr view 10802 --json state` (`MERGED`) and confirm `quest/m3/release/cut.md` no longer exists on `main`.

## Related

- [0.22.0 release cut](/quest/m3/release/cut.md) - must merge before `release/`, audits, and cut-gated quests move
