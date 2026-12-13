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

Decided 2026-12-12 (maintainer, /quest-run): ✅ drop the planned `cut-gate/`
epic (have `cycle-cut.md` directly require `<v+1>/README.md`,
`<v>.x/audit-perf.md`, and `<v>.x/vendor-sync/README.md`), centralize
recurring-audit and `vendor-sync/` recurrence in
[quest/README.md](/quest/README.md) (`quest rm` + fresh next-run quest in the
holding milestone gated on `cycle-cut.md`, never `quest mv`), carry
`quest/m3/release/cut.md`'s standing breaking-cut procedure into `cycle-cut.md`
before retiring `cut.md`, drop stale conditional `#10802` prose, drop
`kixel-net/` (owned by `m3-epics.md`), own `c/` and `vendor-sync/` here
(removed from `m3-epics.md`), move `ffi-exporter.md` and `c/` to `0.23/` in the
same PR as `c-publish.md`/`c-retire.md` to `0.24/`, and include the omitted
cut-gated quests (`nixpkgs-relay.md`, `release-tag-publishers.md`,
`remove-deprecated-apis.md`).

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md).

`0.22.0` already merged into `release` in
[moq-dev/moq#10834](https://github.com/moq-dev/moq/pull/10834) (`c17e69b04d`);
[moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802) set
`version.json` `phase = "additive"` and updated the smoke clients on
2026-12-07. Then:

1. **Create `/quest/0.24/cycle-cut.md` and retire `/quest/m3/release/cut.md`:**
   - First create `/quest/0.24/cycle-cut.md` (carrying the standing breaking-cut
     procedure and rollover rules below before retiring `cut.md`), and if
     `quest/m4/` or `quest/m5/` still holds quests, repoint
     `quest/m4/README.md` and `quest/m5/README.md`'s `## Required` from
     `/quest/m3/release/cut.md` to `/quest/0.24/cycle-cut.md` so unmigrated
     `m4`/`m5` quests never unblock before `m4-triage` and `m5-triage` finish.
   - Retire `/quest/m3/release/cut.md` with `quest rm` (dropping it from every
     remaining `Required`), verifying its open
     `[#10476](https://github.com/moq-dev/moq/issues/10476)` `@moq/libav` npm
     publish check (closing `#10476` if published, or carrying its check and
     `## Closes` into `/quest/0.22.0/release/cut.md` if not).
2. **Release epic (`quest/m3/release/`):**
   - Move `0.22.0` post-publication proofs and adoption quests (`assets-release`,
     `cpp-release`, `demos-deploy`, `doc-markdown`, `moq-sh-deploy`,
     `qmux-js-retire`, `qmux-rs-retire`, `retired-names`,
     `runner-client-bump`, plus `README.md`) into `quest/0.22.0/release/`.
   - Move `c-publish.md` to `quest/0.24/` requiring `/quest/0.24/cycle-cut.md`
     (and its rewritten `/quest/0.23/c/README.md` prerequisite) while `moq-c` is
     unpublished, so it never sits inside `0.23` or blocks the cut that
     publishes `moq-c`.
   - Move `c-retire.md` to `quest/0.24/` requiring `c-publish.md`,
     `/quest/0.23/c/consumers.md`, and `/quest/0.24/cycle-cut.md` so it stays
     held behind the cut that publishes `moq-c` until rollover leaves it in
     `<v+1>/`.
3. **Recurring cut quests (standing breaking-cut procedure and rollover rules):**
   - Create `/quest/0.22.0/release/cut.md` as the recurring on-demand patch cut
     with `## Waiting` for the maintainer's cut instruction, checking that
     `main`'s `quest/0/` holds no quest before queueing (per
     [Releases](/RELEASE.md#releases)), and carrying forward the `#11073`
     additive-cut rule from `/quest/m3/release/cut.md` (run a `release-plz` dry
     run first, keep crates bumped only by reverted `!` commits
     `#10828`/`#10316`/`#10840` on patch versions with reverted changelog
     entries dropped, document in `RELEASE.md`, and keep
     `[#11073](https://github.com/moq-dev/moq/issues/11073)` in `## Closes`).
   - Create `/quest/0.24/cycle-cut.md` as the current cycle's ending breaking
     cut directly requiring `/quest/0.23/README.md`,
     `/quest/0.22.x/audit-perf.md`, and `/quest/0.22.x/vendor-sync/README.md`
     (no `cut-gate/` epic), carrying both the standing breaking-cut procedure
     from `quest/m3/release/cut.md` and [Releases](/RELEASE.md#releases) and the
     canonical versioned-milestone rollover rules:
     - **Breaking-cut procedure (carried from `quest/m3/release/cut.md` and
       [Releases](/RELEASE.md#releases)):**
       - Derive the cut's minor `<v>` from the last published minor (one minor
         up per [Releases](/RELEASE.md#releases): `0.23` after `0.22`).
       - Confirm `main`'s `quest/0/` holds no quest before queueing.
       - Re-create the four commit-pinned pre-cut review quests in the active
         fixes milestone's release epic (`<prev>.0/release/`, e.g.
         `0.22.0/release/` for `0.23`):
         [API shape review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/api-review.md),
         [feature review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/feature-review.md),
         [Cargo feature review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/feature-flags.md),
         and
         [migration audit](https://github.com/moq-dev/moq/blob/1e1b1a12c5ca1d97c0ea5a16705f66e541cd3ca0/quest/m3/release/migrate-audit.md),
         each rescoped to what changed since the last breaking cut, requiring
         nothing, and added to `cycle-cut.md`'s `## Required`.
       - Finalize any unpublished wire versions (`-wip`), merge `release` into
         `main` (merge commit with `--admin`, never squashed), advance the
         shared minor with `just version <v>.0` (and verify with `just version`),
         check every `version.json` exemption against its registry by hand and
         bump any changed exempt package and its workspace requirement,
         regenerate `rs/Cargo.nix`, confirm `audit-perf.md`'s and
         `vendor-sync/`'s results still hold on the candidate alongside the
         readiness checks in [Releases](/RELEASE.md#releases), and open the cut
         PR from a branch pinned at the candidate SHA.
       - After `<v>` merges into `release` and every package it bumps is
         published (and **Release remeasure** is checked), reset `version.json`
         `phase = "additive"` on `main` and perform the rollover below.
     - **Versioned-milestone rollover rules:**
       - Create the successor milestones without `## Required` or `## Waiting`
         yet so no `quest mv` or `quest rm` sees an empty prerequisite: `<v>.0`
         (fixes and release ports), `<v>.x` (additive features and hardening),
         and `<v+2>` (next holding bucket; `<v+1>` already exists as the
         current holding bucket and becomes the next breaking milestone).
       - Sort every leftover quest in `<v+1>` (for example `0.24` when
         `<v>=0.23`), including recurring audits, `vendor-sync/`, and
         post-publication proofs:
         - Post-publication proofs whose artifacts `<v>` just shipped (such as
           `c-publish.md`) -> `<v>.0/release/` (dropping their cut `Required`).
         - Patch-safe bug fixes and development velocity -> `<v>.0/`.
         - Patch-safe additive work, recurring audits, and `vendor-sync/` ->
           `<v>.x/` (each follows [Recurring audits](/quest/README.md) when
           finished: `quest rm` + fresh next-run quest in `<v+2>/` gated on
           `/quest/<v+2>/cycle-cut.md`, never `quest mv`).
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
       - Move the recurring on-demand cut into `<v>.0/release/cut.md` so
         `<v>.0` is populated (and `<v>.x` holds the moved recurring audits and
         `vendor-sync/`).
       - Update `<v+1>/README.md` to the breaking-milestone role and add the
         successor milestone gates before running `quest rm`:
         - `<v+1>`: a `Maintainer (action):` item under `## Waiting` for opening
           `phase = "breaking"`, plus `## Required` on `<v>.0` and `<v>.x`.
           Remove the item and prerequisites when opening that phase.
         - `<v+2>`: `## Required` on `<v+1>`.
       - Create the successor cycle cut `/quest/<v+2>/cycle-cut.md` directly
         requiring `/quest/<v+1>/README.md`, `/quest/<v>.x/audit-perf.md`, and
         `/quest/<v>.x/vendor-sync/README.md` (carrying forward this standing
         breaking-cut and rollover procedure), repoint
         `quest/parked/README.md`'s `## Required` to `/quest/<v+2>/cycle-cut.md`
         in the same PR (so `parked` never unblocks when the old cut deletes
         itself), update [quest/README.md](/quest/README.md) and
         [quest/0/README.md](/quest/0/README.md) links to the new active
         milestones before running `quest rm` on old milestones, delete the
         finished cycle cut (`/quest/<v+1>/cycle-cut.md`), and retire every
         empty finished version directory (`0.22.0`, `0.22.x`, `0.23`) with
         `quest rm`.
4. **Recurring audits (`quest/m3/audit-*.md` and `quest/0.22.x/audit-brainstorm.md`):**
   - Move `audit-ci.md`, `audit-code.md`, `audit-cost.md`, `audit-deps.md`,
     `audit-docs.md`, `audit-instructions.md`, `audit-interop.md`,
     `audit-invariants.md`, and `audit-perf.md` into `quest/0.22.x/`.
   - Remove the stale per-file recurrence paragraphs in the audit quests
     (`audit-perf.md`, `audit-interop.md`, `0.22.x/audit-brainstorm.md`, and any
     others) so every recurring audit follows the centralized **Recurring
     audits** rule in [quest/README.md](/quest/README.md) (`quest rm` + fresh
     next-run quest in the holding milestone gated on `cycle-cut.md`, never
     `quest mv`).
5. **Cut-gated quests:**
   - Move `ffi-exporter.md` and `c/` to `quest/0.23/` in this same PR as moving
     `c-publish.md` and `c-retire.md` to `quest/0.24/` (`quest check` requires
     it, since `c-publish.md`/`c-retire.md` depend on `c/` and `c/` depends on
     `ffi-exporter.md`).
   - Move `vendor-sync/` into `quest/0.22.x/` (directly required by
     `/quest/0.24/cycle-cut.md`) and replace `vendor-sync/README.md`'s stale
     recurrence paragraph (`/quest/m4/cycle-cut.md`, `/quest/m3/cut-gate/`) with
     a reference to [Recurring audits](/quest/README.md) (`quest rm` + recreate
     under the next holding milestone gated on its `cycle-cut.md`, never
     `quest mv`).
   - Move the remaining unclaimed quests gated on `/quest/m3/release/cut.md`
     into their target versioned milestones: `cpp-ffi-reuse.md`,
     `crates-trusted-publisher.md`, `nixpkgs-relay.md`, and
     `release-tag-publishers.md` into `0.22.0`/`0.22.x`, and
     `moq-wire-crate.md` and `remove-deprecated-apis.md` into `0.23/` (updating
     `remove-deprecated-apis.md`'s next-run recurrence to
     `/quest/0.24/cycle-cut.md`). Leave `kixel-net/` to
     [m3-epics](/quest/0.22.0/resplit-milestones/m3-epics.md) (not cut-gated).
6. Move with `quest mv` and verify with `quest check` and `just check`.
