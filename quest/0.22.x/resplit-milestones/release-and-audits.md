# [M] Re-split legacy release epic, recurring audits, and cut-gated quests

## Goal

Once the post-publication `0.22.0` cut PR on `main`
([moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802)) merges to
`main`, any remaining `/quest/m3/release/cut.md` or legacy `m1`/`m3`/`m4` cut
artifacts are retired or moved (keeping `m4`/`m5` gated until drained), every
remaining quest in `quest/m3/release/`, all nine `quest/m3/audit-*.md` quests,
and any legacy quests blocked solely on `cut.md` are moved to the versioned
milestones, and the recurring on-demand cut (`/quest/0.22.x/release/cut.md`)
and ending cycle cut (`/quest/0.24.0/cycle-cut.md`) carry the canonical
versioned-milestone rollover rules.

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
   - First create `/quest/0.24.0/cycle-cut.md` (below), and if `quest/m4/` or
     `quest/m5/` still holds quests, repoint `quest/m4/README.md` and
     `quest/m5/README.md`'s `## Required` from `/quest/m3/release/cut.md` to
     `/quest/0.24.0/cycle-cut.md` so unmigrated `m4`/`m5` quests never unblock
     before `m4-triage` and `m5-triage` finish.
   - If `/quest/m3/release/cut.md` is still present on `main` after `#10802`
     merges, retire it with `quest rm` (dropping it from every remaining
     `Required`).
   - If `#10802` followed `cut.md`'s old wording and re-created
     `/quest/m1/release/cut.md`, `/quest/m4/cycle-cut.md`, or
     `/quest/m3/cut-gate/`, move or replace them with the versioned paths below:
     `/quest/0.22.x/release/cut.md`, `/quest/0.24.0/cycle-cut.md`, and
     `/quest/0.22.x-later/cut-gate/` (non-breaking cut-gate checks live in
     `0.22.x-later` rather than parked `0.23.0`/`0.23.0-wire` so perf and
     vendor-sync checks can run before opening the short wire phase, and
     `/quest/0.24.0/cycle-cut.md` requires `/quest/0.22.x-later/cut-gate/README.md`
     directly).
2. **Release epic (`quest/m3/release/`):**
   - Move `0.22.0` post-publication proofs and adoption quests (`assets-release`,
     `cpp-release`, `dart-publish`, `demos-deploy`, `doc-markdown`,
     `moq-sh-deploy`, `qmux-js-retire`, `qmux-rs-retire`,
     `relay-loader-adoption`, `retired-names`, `runner-client-bump`,
     `smoke-bindings-rename`, plus `README.md`) into `quest/0.22.x/release/`.
   - Move `c-publish.md` to `quest/0.24.0/` requiring
     `/quest/0.24.0/cycle-cut.md` while `moq-c` is unpublished (so it never
     sits inside `0.23.0` or blocks the cut that publishes `moq-c`).
   - Move `c-retire.md` to `quest/0.24.0/` requiring **both** `c-publish.md`
     and `/quest/0.24.0/cycle-cut.md`. Keeping `/quest/0.24.0/cycle-cut.md` as
     a direct `Required` ensures that even if an optional mid-cycle `0.23.0`
     API cut publishes `moq-c` and `c-publish.md` passes on `0.23.x`,
     `c-retire.md` never becomes eligible during the wire phase before the
     ending wire cut moves it into `<v+1>.0/`.
3. **Recurring cut quests (canonical versioned-milestone rollover rules):**
   - Ensure `/quest/0.22.x/release/cut.md` exists as the recurring on-demand
     `additive` patch (or optional mid-cycle `api`) cut with `## Waiting` for
     the maintainer's cut instruction, checking that `main`'s `quest/0-urgent/`
     holds no quest before queueing (per [Releases](/RELEASE.md#releases)), and
     carrying forward the `#11073` additive-cut rule from
     `/quest/m3/release/cut.md` (run a `release-plz` dry run first, keep crates
     bumped only by reverted `!` commits `#10828`/`#10316`/`#10840` on patch
     versions with reverted changelog entries dropped, document in `RELEASE.md`,
     and keep `[#11073](https://github.com/moq-dev/moq/issues/11073)` in
     `## Closes`).
     Record the optional mid-cycle API cut rule: if an optional mid-cycle API
     cut publishes minor `<v>` (for example `0.23.0`) while `<v>.0-wire` still
     remains for the cycle's wire phase, that post-publication PR on `main`:
     - Creates `<v>.x` (and `<v>.x-later` if needed), moves the recurring
       on-demand cut into `<v>.x/release/cut.md`, and moves every
       post-publication proof whose artifact `<v>` just shipped (such as
       `c-publish.md`) into `<v>.x/release/` (dropping its cut `Required`).
     - Shifts the holding bucket from `<v+1>.0` (for example `0.24.0`, carrying
       `cycle-cut.md` and `c-retire.md`) to `<v+2>.0` (`0.25.0`), moves
       `<v>.0-wire`'s remaining quests into a new `<v+1>.0-wire` (`0.24.0-wire`)
       so `<v>.x < <v>.x-later < <v+1>.0-wire < <v+2>.0 < parked` holds in
       `comparePaths`, preserves `c-retire.md`'s existing `c-publish.md`
       `Required` link as rewritten by `quest mv` (or absent if `c-publish.md`
       already finished) alongside `/quest/<v+2>.0/cycle-cut.md`, retires empty
       `<v>.0`, `<v>.0-wire`, and `<v+1>.0` with `quest rm`, and then adds the
       successor gates once every target milestone is populated: `<v+1>.0-wire`
       gets `## Parked` for `phase = "wire"` plus `## Required` on `<v>.x` (and
       `<v>.x-later` if populated; opening `phase = "wire"` removes both
       `## Parked` and `## Required`, leaving `<v>.x/release/cut.md` and the
       patch milestones alive until the wire cut publishes), and `<v+2>.0` gets
       `## Required` on `<v+1>.0-wire`.
   - Ensure `/quest/0.24.0/cycle-cut.md` exists as the current cycle's ending
     breaking/wire cut requiring `/quest/0.23.0/README.md`,
     `/quest/0.23.0-wire/README.md`, and `/quest/0.22.x-later/cut-gate/README.md`
     (once populated; if any is empty until another batch merges, let the
     closing sweep add those `Required` links), carrying these canonical
     ending-cut rollover rules:
     - Derive the cut's minor `<v>` from the last published minor (one minor up
       per [Releases](/RELEASE.md#releases): `0.23.0` if no mid-cycle API cut
       shipped, or `0.24.0` if an optional `0.23.0` API cut shipped first).
     - Confirm `main`'s `quest/0-urgent/` holds no quest before queueing.
     - After `<v>` publishes, create the successor milestones from `<v>`
       without `## Required` or `## Parked` yet so no `quest mv` or `quest rm`
       sees an empty prerequisite: `<v>.x`, `<v>.x-later`, `<v+1>.0`,
       `<v+1>.0-wire`, and `<v+2>.0`.
     - Sort every leftover quest from the old holding bucket (`0.24.0` when
       `<v>=0.23.0`, or `0.25.0` when `<v>=0.24.0`), including recurring audits
       and post-publication proofs:
       - Post-publication proofs whose artifacts `<v>` just shipped (such as
         `c-publish.md`) -> `<v>.x/release/` (dropping their cut `Required`).
       - Patch-safe non-breaking work and recurring audits -> `<v>.x` or
         `<v>.x-later` by importance (updating each audit's next-run recurrence
         to `<v+2>.0` requiring `/quest/<v+2>.0/cycle-cut.md`).
       - Breaking API work (including `c-retire.md`, preserving its existing
         `c-publish.md` `Required` link as rewritten by `quest mv` or omitting
         it once `c-publish.md` has finished, and dropping the finished cut
         `Required`) -> `<v+1>.0`.
       - Wire-breaking work -> `<v+1>.0-wire`.
       - Low-priority work nobody waits on yet -> `<v+2>.0`.
     - Move the recurring on-demand cut into `<v>.x/release/cut.md` and create
       the new non-breaking cut gate in `<v>.x-later/cut-gate/` so both `<v>.x`
       and `<v>.x-later` are populated.
     - Add the successor milestone gates before running `quest rm`:
       - `<v+1>.0`: `## Parked` (`phase = "api"`) plus `## Required` on `<v>.x`
         and `<v>.x-later` (both removed when opening `phase = "api"`).
       - `<v+1>.0-wire`: `## Parked` (`phase = "wire"`) plus `## Required` on
         `<v+1>.0`.
       - `<v+2>.0`: `## Required` on `<v+1>.0` and `<v+1>.0-wire`.
     - Create the successor cycle cut `/quest/<v+2>.0/cycle-cut.md` (requiring
       `<v+1>.0`, `<v+1>.0-wire`, and `<v>.x-later/cut-gate/README.md`), repoint
       `quest/parked/README.md`'s `## Required` to `/quest/<v+2>.0/cycle-cut.md`
       in the same PR (so `parked` never unblocks when the old cut deletes
       itself), delete the finished cycle cut, and retire every empty finished
       version directory (`0.22.x`, `0.22.x-later`, `0.23.0`, `0.23.0-wire`,
       and any empty old holding bucket) with `quest rm`.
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
