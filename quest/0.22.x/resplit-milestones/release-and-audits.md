# [M] Re-split legacy release epic, recurring audits, and cut-gated quests

## Goal

Once the post-publication `0.22.0` cut PR on `main`
([moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802)) merges to
`main`, any remaining `/quest/m3/release/cut.md` or legacy `m1`/`m3`/`m4` cut
artifacts are retired or moved, every remaining quest in `quest/m3/release/`,
all nine `quest/m3/audit-*.md` quests, and any legacy quests blocked solely on
`cut.md` are moved to the versioned milestones, and the recurring on-demand cut
(`/quest/0.22.x/release/cut.md`) and ending cycle cut
(`/quest/0.24.0/cycle-cut.md`) carry updated versioned-milestone recurrence
rules.

## Plan

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

`0.22.0` already merged into `release` in
[moq-dev/moq#10834](https://github.com/moq-dev/moq/pull/10834) (`c17e69b04d`);
[moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802) is the
post-publication PR targeting `main` that sets `version.json`
`phase = "additive"` and updates the smoke clients. Once `#10802` merges to
`main`:

1. **Retire or reconcile legacy cut artifacts from `#10802`:**
   - If `/quest/m3/release/cut.md` is still present on `main` after `#10802`
     merges, retire it with `quest rm` (dropping it from every `Required` and
     lifting `m4`/`m5`'s legacy cut gate).
   - If `#10802` followed `cut.md`'s old wording and re-created
     `/quest/m1/release/cut.md`, `/quest/m4/cycle-cut.md`, or
     `/quest/m3/cut-gate/`, move or replace them with the versioned paths below
     (`/quest/0.22.x/release/cut.md`, `/quest/0.24.0/cycle-cut.md`, and
     `/quest/0.23.0-wire/cut-gate/` or `/quest/0.23.0/cut-gate/`) so no legacy
     cut paths remain in `m1`, `m3`, or `m4`.
2. **Release epic (`quest/m3/release/`):**
   - Move `0.22.0` post-publication proofs and adoption quests (`assets-release`,
     `cpp-release`, `dart-publish`, `demos-deploy`, `doc-markdown`,
     `moq-sh-deploy`, `qmux-js-retire`, `qmux-rs-retire`,
     `relay-loader-adoption`, `retired-names`, `runner-client-bump`,
     `smoke-bindings-rename`, plus `README.md`) into `quest/0.22.x/release/`.
   - Move `c-publish.md` to `quest/0.24.0/` requiring
     `/quest/0.24.0/cycle-cut.md` while `moq-c` is unpublished (so it never
     sits inside `0.23.0` or blocks the cut that publishes `moq-c`). Whichever
     breaking cut publishes `moq-c` (`<v>`, whether an optional mid-cycle
     `0.23.0` API cut or the ending wire cut) moves `c-publish.md` into
     `<v>.x/release/` and drops its cut `Required`, so verification runs
     immediately on `<v>.x` instead of staying parked in the next API
     milestone.
   - Move `c-retire.md` to `quest/0.24.0/` keeping its `Required` on
     `c-publish.md`, so `libmoq` retires in the next gated breaking API
     milestone (`<v+1>.0/`) after `c-publish.md` passes on `<v>.x`.
3. **Recurring cut quests:**
   - Ensure `/quest/0.22.x/release/cut.md` exists as the recurring on-demand
     `additive` patch (or optional mid-cycle `api`) cut with `## Waiting` for
     the maintainer's cut instruction, checking that `main`'s `quest/0-urgent/`
     holds no quest before every cut, and noting that an optional mid-cycle
     `api` cut publishing minor `<v>` releases any post-publication proof whose
     artifact it shipped (such as `c-publish.md`) into `<v>.x/release/`.
   - Ensure `/quest/0.24.0/cycle-cut.md` exists as the current cycle's ending
     breaking/wire cut requiring `/quest/0.23.0/README.md` and
     `/quest/0.23.0-wire/README.md` (once populated; if either is still empty
     until another batch merges, let the closing sweep add the `Required` links)
     with these updated versioned-milestone recurrence rules:
     - Derive the cut's minor `<v>` from the last published minor (one minor up
       per [Releases](/RELEASE.md#releases): `0.23.0` if no mid-cycle API cut
       shipped, or `0.24.0` if an optional `0.23.0` API cut shipped first).
     - Check that `main`'s `quest/0-urgent/` holds no quest before cutting.
     - After `<v>` publishes, create successor milestones from `<v>` (`<v>.x`,
       `<v>.x-later`, `<v+1>.0` parked, `<v+1>.0-wire` parked, `<v+2>.0`), move
       the recurring on-demand cut into `<v>.x/release/cut.md`, move every
       post-publication proof whose artifact `<v>` just shipped (such as
       `c-publish.md`) into `<v>.x/release/` (keeping breaking retirements such
       as `c-retire.md` in `<v+1>.0/` with their `Required` on that proof),
       create the successor cycle cut `/quest/<v+2>.0/cycle-cut.md` and repoint
       `quest/parked/README.md`'s `## Required` to it in the same PR (so
       `parked` never unblocks when the old cut deletes itself), and retire
       empty finished version directories (`0.22.x`, `0.22.x-later`, `0.23.0`,
       `0.23.0-wire`) with `quest rm` instead of shifting `m1`-`m5`.
4. **Recurring audits (`quest/m3/audit-*.md`):**
   - Move `audit-code.md`, `audit-cost.md`, `audit-deps.md`, `audit-docs.md`,
     `audit-instructions.md`, `audit-interop.md`, `audit-perf.md`,
     `audit-tests.md`, and `audit-tree.md` into `quest/0.22.x-later/` (and
     update each quest's next-run recurrence to `quest/0.24.0/` gated on
     `/quest/0.24.0/cycle-cut.md`).
5. **Cut-gated quests:**
   - Move any unclaimed quests whose only prior blocker was
     `/quest/m3/release/cut.md` (`ffi-exporter.md`, `c/`, `cpp-ffi-reuse.md`,
     `crates-trusted-publisher.md`, `moq-wire-crate.md`, `kixel-net/`) into
     their target versioned milestones (`0.22.x`, `0.23.0`, or `0.23.0-wire`).
6. Move with `quest mv` and verify with `quest check` and `just check`.

## Waiting

- moq-dev/moq: [the post-publication 0.22.0 cut PR on main](https://github.com/moq-dev/moq/pull/10802) merges to `main`. Check with `gh pr view 10802 --json state,baseRefName` (`MERGED` into `main`).
