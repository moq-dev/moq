# [L] Cut the breaking release that ends the cycle and roll the milestones over

## Goal

The cycle's breaking release (one minor above the last published one: `0.23`
after `0.22`) merges into `release` with its finalized wire versions and shared
minor, every package it bumps publishes, `main` returns to
`phase = "additive"`, and the version-named milestones roll over so the next
cycle's fixes, additive, breaking, and holding milestones exist, every leftover
quest sits in one of them, and this cut re-creates itself as the successor
cycle cut.

## Plan

Lives in the holding milestone because it requires the whole breaking
milestone (`0.23`), which therefore cannot hold it. This cycle's performance
audit, the checks the cut needs that break nothing (decided 2026-12-12,
maintainer, /quest-run: no separate `cut-gate/` epic), already finished with
its results in [release-perf.md](/.github/release-perf.md), as did vendor
sync. The on-demand patch cut is
[0.22.0/release/cut.md](/quest/0.22.0/release/cut.md); [Releases](/RELEASE.md#releases)
describes both kinds.

### Breaking-cut procedure

Each step follows [Releases](/RELEASE.md#releases) and
[Versions](/RELEASE.md#versions); confirm the maintainer's cut instruction
before executing it.

- Derive the cut's minor `<v>` from the last published minor, one minor up
  (`0.23` after `0.22`).
- Before anything else, re-create the four pre-cut review quests in the active
  fixes milestone's release epic (`<prev>.0/release/`, such as
  `0.22.0/release/` for `0.23`) from their last versions:
  [API shape review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/api-review.md),
  [feature review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/feature-review.md),
  [Cargo feature review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/feature-flags.md),
  and
  [migration audit](https://github.com/moq-dev/moq/blob/1e1b1a12c5ca1d97c0ea5a16705f66e541cd3ca0/quest/m3/release/migrate-audit.md).
  Rescope `api-review.md` as a lightweight delta pass over only public APIs
  added or changed during `<v>` after `<v>/audit-api.md`'s audited head commit
  (recorded in `<v+1>/audit-api.md`'s Plan), or everything since the last
  breaking cut when `<v+1>/audit-api.md` records no audited head, since
  `<v>/audit-api.md` already audited `<prev>.x`'s additive changes; rescope the
  other three Goals to what changed since the last breaking cut. Give each no
  `## Required`, and add each to this quest's `## Required`.
- Confirm `main`'s `quest/0/` holds no quest before queueing.
- Finalize every unpublished wire version (`-wip`).
- Merge `release` into `main` as a merge commit with `--admin`, never squashed,
  keeping `release`'s published versions, `CHANGELOG.md` entries, and the
  behavior (not just the text) of every `release`-only fix
  (`git log --no-merges origin/main..origin/release`), with a test of each on
  the candidate.
- One-time for `0.23` ([#13641](https://github.com/moq-dev/moq/issues/13641)):
  right after `release` merges into `main`, run `just version --group kuic
  0.2.0` (so published `moq-net` `0.22` crates cannot resolve the paused-only
  eviction in `kuic`). `main` already dropped the `cfg(any())` `moq-net` guard
  in `rs/kuic/Cargo.toml` and its `sh/rs/select.sh` case, so keep both deleted
  through that merge. Move `qmux` to `0.9.0` (its public types now name
  `kixel-net`, not `moq-net`), `kixel-net` to `0.2.0`, and `@moq/qmux` to
  `0.5.0` (dropped `WebSocketStreamLike` and DOM-only types + raised `node >= 22`)
  in the same PR; confirm `kio` / `kio-macros` are already at `0.8.0` (bumped
  from `0.7.x` on `main`).
- Advance the shared minor with `just version <v>.0` and verify with
  `just version`. `just version` skips every package off the shared minor (`version.json`
  `exemptions` and `groups`): check each against its registry by hand, move a
  broken group together with `just version --group <group> <minor>`, bump any
  changed exempt package past its newest published version, and raise each
  workspace requirement to match. If `rs/libmoq` still exists, exempt it first so
  it stays on [0.22, its final line](/quest/parked/c-retire.md), pin its
  baseline to 0.22 in `sh/api-diff/ffi_baseline.py` (since `just api-diff
  --since-minor` fails when a minor has no `libmoq` release), and move any
  `## 0.22 -> 0.23` heading in `rs/libmoq/MIGRATE.md` under its `0.22.x` patch
  section.
- List every package the cut publishes that its registry does not have yet.
  Claim each new crate and add its trusted publisher before the cut, as
  [Releases](/RELEASE.md#releases) describes. Claim each new npm package with a
  `0.0.0` placeholder publish, then create its trusted publisher (`npm trust
  github @moq/<name> --file release-js.yml --repository moq-dev/moq
  --environment npm --allow-publish --allow-stage-publish`) no more than about
  48 hours before the cut publishes it, since npm expires one no OIDC exchange
  has validated.
- Re-check each changed package's `MIGRATE.md` `<prev> -> <v>` section on the
  candidate, including breaks from the `release`-to-`main` merge and the
  version bump, and compile-check the new-side examples. For `0.23`, explicitly
  verify the `MIGRATE.md` coverage of every exempt/grouped crate (`kio` `0.7 -> 0.8`,
  `kuic`, `kuic-sock`, `kongest`, `kixel-net`, `qmux`, `@moq/qmux` removing the
  stale `WebSocketStreamLike` note), `rs/moq-crypto`, `rs/moq-uring`,
  `rs/moq-stats` (`#15047`), all JS packages (`hang`, `room`, `json`, `qmux`,
  `msf`, `signals`, `clock`, `watch`, `publish`, `net`, and contradictory
  `js/auth`), and active FFI wrappers (`c/moq`, `cpp/moq`, `py/moq-rs` `#14784`),
  and drop the 0.22-only `--features async` note from `skills/moq/SKILL.md`.
- Confirm [release-perf.md](/.github/release-perf.md) and the latest
  `vendor-sync/` results still hold on the
  candidate, alongside the readiness checks in [Releases](/RELEASE.md#releases)
  (wire compatibility, package dry-runs, draft checks, all-language interop,
  smoke clients updated to the APIs being published, the kuic hardware
  comparison when in scope, and a two-relay rolling upgrade and rollback
  against the last published relay with a reader attached through each roll).
  Attach the report-only relay instructions comparison against `origin/release`
  (`just bench-profile instructions` for `chat` and `fanout` at 2 and 16
  workers), which has no pass/fail threshold.
- Open the cut PR from a branch pinned at the candidate `main` SHA (such as
  `cut/<v>.0`), attaching each result to that SHA in its body so a later push
  visibly invalidates it, and land it through the `release` merge queue.
- After `<v>` merges into `release` and every package it bumps is published
  (crates.io, npm, and the binding GitHub releases), check **Release
  remeasure** and its pin-update PR, reset `version.json`
  `phase = "additive"` on `main`, and perform the rollover below in that PR.

### Versioned-milestone rollover

With `<v>` the published minor (`0.23`), `<prev>` the minor before it
(`0.22`), `<v+1>` the current holding milestone (`0.24`), and `<v+2>` the next
one (`0.25`):

1. Create any missing successor milestones without `## Required` or `## Waiting`
   yet, so no `quest mv` or `quest rm` sees an empty prerequisite: `<v>.0`
   (fixes, development velocity, and release ports), `<v>.x` (additive features
   and hardening; if `<v>.x` was pre-created ahead of the cut, preserve it and
   remove its `## Waiting` and `## Required` sections so it unparks as the
   active additive milestone), and `<v+2>` (next holding bucket). `<v+1>`
   already exists and becomes the next breaking milestone.
2. Sort every leftover quest in `<v+1>`, including `vendor-sync/`,
   `audit-api.md`, `remove-deprecated-apis.md`, and post-publication proofs:
   - Post-publication proofs whose artifacts `<v>` just shipped (such as
     `c-publish.md`) -> `<v>.0/release/`, dropping their cut `Required`.
   - Patch-safe bug fixes and development velocity -> `<v>.0/`.
   - Patch-safe additive work and `vendor-sync/` -> `<v>.x/`. `vendor-sync/`
     follows [Recurring quests](/quest/README.md) when finished: `quest rm`
     plus a fresh next-run questline in `<v+2>/` gated on
     `/quest/<v+2>/cycle-cut.md`, never `quest mv`.
   - Breaking API and wire work stays in `<v+1>`, dropping the finished cut's
     `Required` from every quest staying here: breaking-phase recurring quests
     (`audit-api.md`, updating its baseline to the published `<v>.0` cut
     commit, and `remove-deprecated-apis.md`) and `c-retire.md` (keeping its
     `c-publish.md` `Required` as `quest mv` rewrites it, or omitting it once
     `c-publish.md` has finished).
   - Low-priority work nobody waits on yet -> `<v+2>`.
3. Move every quest still open in `<prev>.0` and `<prev>.x` (such as
   `test-flakes-N`, `interop-green`, velocity work, still-relevant fixes or
   additive work) into `<v>.0` or `<v>.x` (or `<v+2>` if deferred), so the
   retired patch milestones empty cleanly and never linger ahead of `<v>.0`.
4. Move the recurring on-demand cut into `<v>.0/release/cut.md`, so `<v>.0` is
   populated (`<v>.x` holds the moved `vendor-sync/`).
5. Rewrite `<v+1>/README.md` for its breaking-milestone role and add the
   successor gates before running `quest rm`:
   - `<v+1>`: a `Maintainer (action):` `## Waiting` item for opening
     `phase = "breaking"`, plus `## Required` on `<v>.0` and `<v>.x`, both
     removed by the PR that opens that phase.
   - `<v+2>`: `## Required` on `<v+1>`.
6. Create the successor cycle cut `/quest/<v+2>/cycle-cut.md`, carrying this
   procedure forward and directly requiring `/quest/<v+1>/README.md` and
   `/quest/<v>.x/vendor-sync/README.md`.
   Repoint `quest/parked/README.md`'s `## Required` to it in the same PR, so
   `parked` never unblocks when this cut deletes itself.
7. Update the milestone list in [quest/README.md](/quest/README.md) and the
   links in [quest/0/README.md](/quest/0/README.md) to the new active
   milestones, delete this finished cut, and retire every empty finished
   version directory (`<prev>.0`, `<prev>.x`, `<v>`) with `quest rm`.

Only `/quest-delete` ends the recurrence.

## Required

- [0.23](/quest/0.23/README.md) - the cycle's breaking milestone (`<v>`) finishes or defers its work

## Closes

- [#13641](https://github.com/moq-dev/moq/issues/13641)
