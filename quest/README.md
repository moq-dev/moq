# MoQ questline

## Goal

Keep the repository's living work organized as visible, versioned quests,
grouped into milestones ordered by priority.

## Plan

Milestones use version-based names ordered by `comparePaths` (natural digit
order, digits before letters), so finished version directories retire with
`quest rm` instead of shifting hundreds of files at each cut:

- [0-urgent](/quest/0-urgent/README.md) (permanent first milestone, replacing
  retired `m0`): release blockers and urgent fixes that block every release
  (broken release checks, regressions and flakes found in release-check suites
  by a release check or Nightly batch, [kuic landing-count](/quest/m3/kuic-perf/landing.md)
  regressions, and fixes that cannot wait for their milestone, breaking or not).
  `quest land` currently files merge-queue `flaky/` disables into the first
  milestone in `comparePaths` order (`0-urgent`, via
  [kixel-ai/quest#1391](https://github.com/kixel-ai/quest/issues/1391)); move
  non-release-blocking `flaky/` quests out into `test-flakes-N` in the active
  patch milestone's `-later` wave. Maintainers file red release-gating suite
  blockers here manually until `kixel-ai/quest`'s `red-suites` filer ships.
  Before queueing any cut, backport, or `release-plz` patch into `release`,
  confirm that `main`'s `quest/0-urgent/` holds no quest (see
  [Releases](/RELEASE.md#releases)). Porting a fix onto `release` is release
  work, not a blocker: the fix lands on `main` and deletes its `0-urgent`
  quest, and the port quest goes in the active patch milestone, so it never
  blocks the backport it describes.
- [0.22.x](/quest/0.22.x/README.md) (Wave 1 patch-safe): high-priority additive
  features and bug fixes with no public API break and no wire change,
  prioritizing what `moq.pro` (`m1`-`m2`) and `kixel.ai` (`m1`) wait on now,
  post-`0.22.0` release wrap-up and recurring on-demand cuts, `release` backport
  ports, and bugs in shipped code.
- [0.22.x-later](/quest/0.22.x-later/README.md) (Wave 2 patch-safe):
  second-wave additive work, scale, telemetry, peripherals, and hardening with
  no public API break and no wire change, covering what `moq.pro` (`m3`) and
  `kixel.ai` (`m2`) wait on, active correctness, formal verification, fuzzing,
  simulation, UX quality, agent guardrails, signal-only flake tracking
  (`interop-green` and `test-flakes-N`), CI cost, recurring audits, and
  relay/transport performance.
- [0.23.0](/quest/0.23.0/README.md) (breaking API): semver-breaking public API,
  CLI, config, env-var, and binding changes with no wire change. Blocked on
  `0.22.x` and `0.22.x-later` and parked while `version.json`
  `phase = "additive"`; opens when the maintainer finishes or defers selected
  additive work, sets `phase = "api"`, and removes `## Parked` and `## Required`
  (leaving `0.22.x` and `0.22.x-later` open for `release` backport ports, the
  recurring on-demand `release/cut.md`, `cut-gate/`, and signal-only flakes
  until the next minor publishes).
- [0.23.0-wire](/quest/0.23.0-wire/README.md) (breaking wire): wire-changing
  and combined API+wire work for `0.23.0` (`kixel-01-wip`, `moq-lite-08-wip`,
  catalog or container format breaks). Blocked on `0.23.0` and parked until the
  maintainer finishes or defers selected `0.23.0` work, sets `phase = "wire"`,
  and removes `## Parked` (dropping `## Required` if any `0.23.0` work remains,
  or retiring an empty `0.23.0` with `quest rm`).
- [0.24.0](/quest/0.24.0/README.md) (next cycle and low-priority work):
  benchmarks, speculative optimizations, tooling, and features nobody waits on
  yet (`moq.pro` `m4`-`m5`), plus the current cycle's ending cut
  (`/quest/0.24.0/cycle-cut.md`), recurring cycle audits, post-publication
  proofs for artifacts the breaking cut will publish, and retirements waiting on
  them. Blocked on `0.23.0` and `0.23.0-wire`.
- [parked](/quest/parked/README.md) (outside-gated and speculative work): work
  waiting on the outside world or speculative ideas with no named consumer
  (`moq.pro` `m6`, `kixel.ai` `m3`), held behind the active cycle cut (each
  cycle cut PR creates its successor and repoints `parked`'s `## Required` to it
  before retiring the finished cut).

Empty `m0` and `m2` are retired; legacy `m1`, `m3` (parked and blocked on
`resplit-milestones` so `quest-run` never starts unclassified legacy quests),
`m4`, and `m5` are being drained and retired by
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md) (decoupled
from the post-publication `0.22.0` cut PR
[moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802), which skips the
legacy re-split). Place every new quest directly in the versioned milestones
above. Every quest is clamped by both release compatibility (per
[Releases](/RELEASE.md#releases)) and `Required` prerequisites (no quest may
require a quest in a later milestone). See
[release-and-audits](/quest/0.22.x/resplit-milestones/release-and-audits.md)
(and `/quest/0.24.0/cycle-cut.md` once created) for the canonical optional API
cut and ending cycle-cut rollover rules.

Test flakes are planned without asking (decided 2026-11-05, maintainer), and
where one goes depends on what found it. A flake a release check or a Nightly
batch finds in a suite the release checks run (Gate, a `Tests` lane, or
another member [release checks](/quest/m3/ci/release-checks.md) lists) is filed
in `0-urgent`, moving its quest there if the open epic already holds it.
Every other flake, such as one `main`'s merge queue, a local run, or a
signal-only suite finds, becomes a child of the open `test-flakes-N` epic in
the active patch milestone's `-later` wave (currently `0.22.x-later`), or of a
fresh one carrying the last epic's rules from git history when none is open
(the last, [test-flakes-5](https://github.com/moq-dev/moq/blob/bd9dc30c4d889a4a062d51df73f9d1654d049135/quest/m3/test-flakes-5/README.md), closed 2026-12-05 with no children left),
except that an Interop flake goes to
[interop green](/quest/m3/interop-green/README.md). Skills that plan follow-ups
plan a reported flake without asking whether or where; the planning PR's review
is the check.

Historical notes below predate the 2026-12-06 switch to version-named
milestones and stay for context:

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works and milestone consistency): ✅ adopt a 3-tier patch-first milestone model at the `0.22.0` cut (`m0` release blockers, `m1` internal changes with no public API or wire impact, `m2` additive public API changes, `m3` breaking API and all wire changes, `m4` later cycle, `m5` deferred) so patch-safe internal hardening and fixes always finish before additive APIs, and both finish before any breaking API or wire work; move active correctness, formal verification, fuzzing, simulation, and UX quality quests from `m4` into `m3` now so the imminent `0.22.0` cut sorts them straight into `m1` ahead of `m2` and `m3` (rejected: repeating 3-tier urgency bands `m1`-`m9`/`m10`; keeping the 2026-11-05/11-09 `m1` additive / `m2` API breaks / `m3` wire / `m4`-`m6` split; pausing to wait on upstream `kixel-ai/quest` version-named milestones, filed in [kixel-ai/quest#1391](https://github.com/kixel-ai/quest/issues/1391)).

Decided 2026-12-02 (maintainer, `/quest-import` of the remaining 70 unlabeled open issues): ✅ every open GitHub issue is triaged into a quest (with the `quest` label) or closed, never left open unlabeled (superseding earlier `Leave open` deferrals in [moq-dev/moq#10292](https://github.com/moq-dev/moq/pull/10292), [moq-dev/moq#10357](https://github.com/moq-dev/moq/pull/10357), and [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178); upstream workflow fix filed in [kixel-ai/quest#1279](https://github.com/kixel-ai/quest/issues/1279)).

Decided 2026-12-01 (maintainer, `/quest-plan` of
[landing counts](/quest/m3/landing-counts/README.md)): ✅ anything in m0 blocks
every release: the cut, a release-plz patch, and a backport (rejected: only the
cut, through `cut.md` requiring m0; per-quest blockers in `cut.md` alone). A
regression or flake in a suite the release checks run, whether a release check
or a Nightly batch finds it, or a regression kuic's landing count finds, is filed in m0, and a maintainer accepts it by
deleting its quest with the decision recorded. A signal-only suite's failure
(Interop, quic-interop, ietf-conformance, Smoke, Cache, sizes, the OSS
scanner, the emulated legs, and the weekly tier) goes to m3 instead: Interop's
to [interop green](/quest/m3/interop-green/README.md), the rest to the open
`test-flakes-N` epic or the ci epic (narrowed 2026-12-01, `/quest-import` of
[moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164), since those
suites gate no release). Work that can only run after a release, such as archiving a mirror
once a package publishes, joins m3, so it never holds the release it waits on
(a quest parked in m0 still holds every release). The `release` branch's merge queue (to be renamed
`stable` under kixel-ai/quest's main/stable contract) and every publisher are
to refuse a release while `main`'s `quest/0-urgent/` holds any quest, through moq's
own `0-urgent` gate in the [release checks](/quest/m3/ci/release-checks.md), since
kixel-ai/quest dropped its `quest check --release` on 2026-12-04. Kixel Quest's
`quest land` is to file a red release check, a red Nightly batch suite
the release checks also run, or a red kuic landing count, in m0 (a signal-only suite files in m3, below), as kixel-ai/quest's
[red suites](https://github.com/kixel-ai/quest/blob/8ecc1f2b54df223f5f6583c25ddc630e9b741017/quest/m0/ci/red-suites.md)
quest plans (decided 2026-12-01, maintainer, `/quest-plan` in kixel-ai/quest,
replacing the `kixel.quest release` check moq had planned, which let backports
pass).

Until the `0.22.0` cut (decided 2026-11-28, maintainer, /quest-run), m0 to m2
focus on the lite-07 freeze and the cut. A quest joins or stays in m0 to m2
only when the cut's `Required` or [lite-07 finalization](https://github.com/moq-dev/moq/pull/10595)
needs it, directly or transitively, or when it makes a semver-breaking API or
wire change, which cannot ship in a patch. m0 holds the cut's operational
blockers: the failures and flakes that turn moq's release checks red, and the
cut's other m0 `Required` entries (the release checks themselves left m0 and
the cut on 2026-12-03, and [scheduled CI passing on `main`](/quest/m3/ci/nightly/README.md)
followed them to m3's ci epic the same day, its three unreproduced flakes
staying open as issues). m2 holds the breaking changes
and the non-breaking work the cut or lite-07 finalization requires; a quest
stays in m2 only for a reason of its own, since the cut waiting on m2 is not
one. m1 holds only in-flight work open PRs claimed before the decision: a
claimed quest stays put, since `quest mv` refuses it, and what its PR leaves
moves to m3 once the claim ends. The exceptions are liveness knobs, which
the cut required and [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) finished (decided 2026-12-01, maintainer),
and SRT handshake panics, which stopped a whole SRT listener and
[moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) finished (decided 2026-12-01, maintainer, `/quest-import` of
[moq-dev/moq#10149](https://github.com/moq-dev/moq/issues/10149)), and
[the sparse-poll cliff](https://github.com/moq-dev/moq/pull/10388), a regression in code
no release has shipped yet (decided 2026-12-02, maintainer, `/quest-plan`).
Every other quest, additive API included,
joins m3 and ships later in a patch version. (Rejected: moving only m1;
keeping all of m0 as an ops bucket.)

The `m9` lab milestone (created 2026-11-12 as `lab`, renamed `m9` 2026-11-13)
was deleted on 2026-11-26 (maintainer, pre-cut audit): almost all of its quests
were internal moq perf, benchmark, `io_uring`, simulation, and video-quality
work rather than separate-repo experiments, so its live quests moved to m4, its
speculative ones to m5, and its redundant/external ones were dropped.

Until the cut, [m4](/quest/m4/README.md) and [m5](/quest/m5/README.md)
require the [release cut](/quest/m3/release/cut.md) (decided 2026-11-13,
maintainer), so spare capacity goes to m0 to m3
instead of to later features. m3 stays open, since it holds the cut and its
migration audit. The cut's PR lifts m4's gate and moves m5's to the next cycle's
cycle cut (`/quest/m4/cycle-cut.md`), below.

No quest requires one in a later milestone (decided 2026-11-13, maintainer):
a blocker ranks by its own milestone, so the earlier quest would stall behind
the later milestone's work. Until the `0.22.0` cut, additive work that builds
on m2 joins m3, which ranks right after m2, rather than m1; after the `0.22.0`
cut, prerequisite clamping places every quest no earlier than its latest
`Required` prerequisite (so internal work building on m2 joins m2, and
internal or additive work building on m3 joins m3).

A change is breaking when it is an API break or a wire change, as
[Releases](/RELEASE.md#releases) defines them. The test is whether it would need a breaking
release if it landed right after the cut, so a change to the next wip version
(lite-08-wip) or to a `main`-only API the cut would publish counts. Decided
2026-12-04 (maintainer): with lite-07 final, this rule names lite-08-wip
instead of lite-07-wip. Until the `0.22.0` cut, a
non-urgent fix that breaks joins m2 (and a non-breaking fix joins m3 unless
the cut or lite-07 finalization needs it, which puts it in m2). After the
`0.22.0` cut (2026-12-04 model), non-urgent breaking API or wire fixes join
m3 (with wire-changing and combined API+wire quests carrying a `## Waiting`
item for `version.json` `phase = "wire"` while `phase` is not `wire`), while
non-breaking fixes join m1 (internal) or m2 (additive public API).
An epic joins the milestone its outcome needs, children included.

Decided 2026-11-05 (maintainer, milestone re-cut): milestones split by kind of
change for the current cycle and by priority after it. This replaces m1 as
"everything before the cut, breaking or not" (2026-10-20). Grouping by kind
could bury urgent breaking work behind additive work, so urgency still wins:
urgent work of either kind joins m0.

After the next cut, each release cycle runs in three phases by kind of
change (decided 2026-11-09, maintainer): additive work, then API breaks, then
wire changes, as [Releases](/RELEASE.md#releases) describes. `main` is
cut on demand in the first two phases, so their cuts are no longer gated on a
milestone; the wire phase is short and its cut ends the cycle. A change to an
unpublished `-wip` wire version is wire work.

The next cut performs a re-split, and each cut that ends a cycle shifts the
milestones (decided 2026-10-19, updated 2026-11-05, 2026-11-09, and 2026-12-04). The
[release cut](/quest/m3/release/cut.md) does both:

- The next cut moves remaining release-execution quests to m1's release
  epic by default, where the on-demand additive and optional mid-cycle API
  cuts recur (decided 2026-12-01: not m0, since anything in m0 blocks every
  release, and not m3, which the cycle cut requires whole), and sorts m3's
  other quests by kind (2026-12-04 rule): internal changes with no public API
  or wire impact (tests, verification, guardrails, refactors, internal bug
  fixes) into m1, additive public API changes (patch-safe; no wire changes)
  into m2, and breaking API changes and all wire changes stay in m3. Then
  apply the prerequisite clamp to every sorted quest (publication and adoption
  follow-ups included) so no quest lands earlier than its latest `Required`
  prerequisite, with one exception: post-publication proofs whose artifacts
  already shipped in the completed cut release into `m1` subject to their
  remaining prerequisites, whereas any post-publication install or archive
  proof (and its dependents) whose artifact still awaits a future breaking cut
  must never sit in `m3` (which `/quest/m4/cycle-cut.md` requires whole); keep
  pre-publication checks in `m3` and place future-cut post-publication proofs
  in `m4` requiring the cut that publishes their artifact
  (`/quest/m4/cycle-cut.md` unless an earlier on-demand API cut ships it). Give
  each wire-only or combined API+wire quest in m3 a `## Waiting` item for
  `Maintainer: version.json phase = "wire"` so wire changes cannot land during
  `phase = "api"`. m4 keeps its quests as later-cycle work, and m5 stays the
  deferred bucket (no m6 is created). m1 is then internal work, m2 additive
  public API work, and m3 breaking API and wire work.
- Each later cycle cut that ends a cycle defaults remaining release-execution
  quests to m1's release epic, sorts m4's quests by kind into m1 (internal),
  m2 (additive public API), and m3 (breaking API and wire), clamps every sorted
  quest so none lands earlier than its latest `Required` prerequisite
  (releasing proofs whose artifacts shipped in the completed cut into `m1`
  subject to their remaining prerequisites, while keeping post-publication
  proofs whose artifacts still await a future breaking cut out of `m3` and
  behind the cut that ships their artifact in `m4`), gives every wire-only
  or combined API+wire quest in m3 a `## Waiting` item for `version.json`
  `phase = "wire"`, leaves m4 empty for the next later cycle (other than
  `/quest/m4/cycle-cut.md` and any post-cut artifact proofs gated on it), and
  keeps m5 as the deferred bucket.

Ordering maps onto the three `phase` values in `version.json` (`additive`, `api`,
and `wire`, as [Releases](/RELEASE.md#releases) defines): m1 (internal) runs first,
then m2 (additive public API), and while `phase` is `additive`, Nightly and the cut
refuse any public API break on `main` (both m1 and m2 are patch-safe). Before opening
the `api` or `wire` phase, the cycle's selected m1 work (other than the recurring
on-demand cut and post-cut follow-ups) and m2 work finish or are explicitly deferred.
Breaking work waits in m3, which spans the `api` and `wire` phases: API-only breaks
land during `phase = "api"` (and may ship in an optional on-demand API cut via
`/quest/m1/release/cut.md`), while wire-only and combined API+wire breaks carry a
`## Waiting` item for `phase = "wire"` and land together only once the maintainer
opens `phase = "wire"`. The cut gate is re-created in m3, which the cycle's ending cut
waits on. That cycle cut (`/quest/m4/cycle-cut.md`) lives in m4, the later-cycle
milestone: it requires both m2 and m3, so it can't sit in an earlier milestone or in
the m3 it waits on (decided 2026-11-14, updated 2026-12-04). m5 requires it, so each
cycle spare capacity goes to m0 to m4, and the hygiene audits recur behind the cut in
m4 so the shift brings each into m1.

The [release execution](/quest/m3/release/README.md) starts once m2 is done.
It publishes artifacts before downstream adoption and rollout can complete.
Critical fixes continue to reach the existing release through backports.

