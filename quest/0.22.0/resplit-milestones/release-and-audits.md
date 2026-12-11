# [M] Re-split legacy release epic, recurring audits, and cut-gated quests

## Goal

Every remaining `/quest/m3/release/cut.md` or legacy `m3`/`m4` cut
artifact is retired or moved (keeping `m4`/`m5` gated until drained), every
remaining quest in `quest/m3/release/`, all remaining `quest/m3/audit-*.md` quests,
and any legacy quests blocked solely on `cut.md` are moved to the versioned
milestones, and the recurring on-demand cut (`/quest/0.22.0/release/cut.md`)
and ending cycle cut (`/quest/0.24/cycle-cut.md`) carry the canonical
versioned-milestone rollover rules.

## Plan

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md).

`0.22.0` already merged into `release` in
[moq-dev/moq#10834](https://github.com/moq-dev/moq/pull/10834) (`c17e69b04d`);
[moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802) is the
post-publication PR targeting `main` that set `version.json`
`phase = "additive"` and updated the smoke clients; it merged on 2026-12-07.
Then:

1. **Retire or reconcile legacy cut artifacts from `#10802`:**
   - First create `/quest/0.24/cycle-cut.md` (below), and if `quest/m4/` or
     `quest/m5/` still holds quests, repoint `quest/m4/README.md` and
     `quest/m5/README.md`'s `## Required` from `/quest/m3/release/cut.md` to
     `/quest/0.24/cycle-cut.md` so unmigrated `m4`/`m5` quests never unblock
     before `m4-triage` and `m5-triage` finish.
   - If `/quest/m3/release/cut.md` is still present on `main` after `#10802`
     merges, retire it with `quest rm` (dropping it from every remaining
     `Required`).
   - If `#10802` followed `cut.md`'s old wording and re-created
     `/quest/m1/release/cut.md`, `/quest/m4/cycle-cut.md`, or
     `/quest/m3/cut-gate/`, move or replace them with the versioned paths below:
     `/quest/0.22.0/release/cut.md`, `/quest/0.24/cycle-cut.md`, and
     `/quest/0.22.x/cut-gate/` (non-breaking cut-gate checks live in `0.22.x`
     rather than parked `0.23` so perf and vendor-sync checks can run before
     cutting `0.23`, and `/quest/0.24/cycle-cut.md` requires
     `/quest/0.22.x/cut-gate/README.md` directly).
2. **Release epic (`quest/m3/release/`):**
   - Move `0.22.0` post-publication proofs and adoption quests (`assets-release`,
     `cpp-release`, `dart-publish`, `demos-deploy`, `doc-markdown`,
     `moq-sh-deploy`, `qmux-js-retire`, `qmux-rs-retire`, `retired-names`,
     `runner-client-bump`, plus `README.md`) into `quest/0.22.0/release/`.
   - Move `c-publish.md` to `quest/0.24/` requiring `/quest/0.24/cycle-cut.md`
     while `moq-c` is unpublished (so it never sits inside `0.23` or blocks the
     cut that publishes `moq-c`).
   - Move `c-retire.md` to `quest/0.24/` requiring **both** `c-publish.md` and
     `/quest/0.24/cycle-cut.md` so it stays held behind the cut that publishes
     `moq-c` until rollover leaves it in `<v+1>/`.
3. **Recurring cut quests (canonical versioned-milestone rollover rules):**
   - Ensure `/quest/0.22.0/release/cut.md` exists as the recurring on-demand
     patch cut with `## Waiting` for the maintainer's cut instruction, checking
     that `main`'s `quest/0/` holds no quest before queueing (per
     [Releases](/RELEASE.md#releases)), and carrying forward the `#11073`
     additive-cut rule from `/quest/m3/release/cut.md` (run a `release-plz` dry
     run first, keep crates bumped only by reverted `!` commits
     `#10828`/`#10316`/`#10840` on patch versions with reverted changelog
     entries dropped, document in `RELEASE.md`, and keep
     `[#11073](https://github.com/moq-dev/moq/issues/11073)` in `## Closes`).
   - Ensure `/quest/0.24/cycle-cut.md` exists as the current cycle's ending
     breaking cut requiring `/quest/0.23/README.md` and
     `/quest/0.22.x/cut-gate/README.md` (once populated; if `cut-gate/` is not
     created yet, add it in the same PR), carrying these canonical ending-cut
     rollover rules:
     - Derive the cut's minor `<v>` from the last published minor (one minor up
       per [Releases](/RELEASE.md#releases): `0.23` after `0.22`).
     - Confirm `main`'s `quest/0/` holds no quest before queueing.
     - After `<v>` publishes, create the successor milestones without
       `## Required` or `## Waiting` yet so no `quest mv` or `quest rm` sees an
       empty prerequisite: `<v>.0` (fixes and release ports), `<v>.x` (additive
       features and hardening), and `<v+2>` (next holding bucket; `<v+1>`
       already exists as the current holding bucket and becomes the next
       breaking milestone).
     - Sort every leftover quest in `<v+1>` (for example `0.24` when
       `<v>=0.23`), including recurring audits and post-publication proofs:
       - Post-publication proofs whose artifacts `<v>` just shipped (such as
         `c-publish.md`) -> `<v>.0/release/` (dropping their cut `Required`).
       - Patch-safe bug fixes and development velocity -> `<v>.0/`.
       - Patch-safe additive work and recurring audits -> `<v>.x/` (updating
         each audit's and `vendor-sync/README.md`'s next-run recurrence to
         `<v+2>` requiring `/quest/<v+2>/cycle-cut.md`).
       - Breaking API and wire work (including `c-retire.md`, preserving its
         existing `c-publish.md` `Required` link as rewritten by `quest mv` or
         omitting it once `c-publish.md` has finished, and dropping the
         finished cut `Required`) -> stays in `<v+1>`.
       - Low-priority work nobody waits on yet -> `<v+2>`.
     - Move any remaining quests still open in `0.22.0` and `0.22.x` (such as
       `test-flakes-N`, `interop-green`, velocity work, still-relevant
       fixes/additive work, or deferred items) into `<v>.0` / `<v>.x` (or
       `<v+2>` if deferred) so the retired patch milestones empty cleanly and
       never linger ahead of `<v>.0`.
     - Move the recurring on-demand cut into `<v>.0/release/cut.md` and create
       the new non-breaking cut gate in `<v>.x/cut-gate/` so both `<v>.0` and
       `<v>.x` are populated.
     - Update `<v+1>/README.md` to the breaking-milestone role and add the
       successor milestone gates before running `quest rm`:
       - `<v+1>`: a `Maintainer (action):` item under `## Waiting` for
         opening `phase = "breaking"`, plus `## Required` on `<v>.0` and
         `<v>.x`. Remove the item and prerequisites when opening that phase.
       - `<v+2>`: `## Required` on `<v+1>`.
     - Create the successor cycle cut `/quest/<v+2>/cycle-cut.md` (requiring
       `<v+1>` and `<v>.x/cut-gate/README.md`), repoint
       `quest/parked/README.md`'s `## Required` to `/quest/<v+2>/cycle-cut.md`
       in the same PR (so `parked` never unblocks when the old cut deletes
       itself), delete the finished cycle cut (`/quest/<v+1>/cycle-cut.md`),
       and retire every empty finished version directory (`0.22.0`, `0.22.x`,
       `0.23`) with `quest rm`.
4. **Recurring audits (`quest/m3/audit-*.md`):**
   - Move `audit-ci.md`, `audit-code.md`, `audit-cost.md`, `audit-deps.md`,
     `audit-docs.md`, `audit-instructions.md`, `audit-interop.md`,
     `audit-invariants.md`, and `audit-perf.md` into `quest/0.22.x/` (and update each quest's next-run
     recurrence to `quest/0.24/` gated on `/quest/0.24/cycle-cut.md`).
   - Keep `audit-brainstorm.md` in `quest/0.22.x/` and give it the same
     cycle-cut recurrence as the moved audits.
5. **Cut-gated quests:**
   - Move any unclaimed quests whose only prior blocker was
     `/quest/m3/release/cut.md` (`ffi-exporter.md`, `c/`, `cpp-ffi-reuse.md`,
     `crates-trusted-publisher.md`, `moq-wire-crate.md`, `kixel-net/`,
     `vendor-sync/`) into their target versioned milestones (`0.22.0`,
     `0.22.x`, or `0.23`), and rewrite `vendor-sync/README.md`'s recurrence to
     re-create the questline under the next versioned milestone gated on
     `/quest/0.24/cycle-cut.md` instead of the retired `/quest/m4/cycle-cut.md`
     and `/quest/m3/cut-gate/`.
6. Move with `quest mv` and verify with `quest check` and `just check`.
