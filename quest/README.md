# MoQ questline

## Goal

Keep the repository's living work organized as visible, versioned quests,
grouped into milestones ordered by priority.

## Plan

m0 holds what blocks every release: broken release checks, the regressions
and flakes a release check or a Nightly batch finds in a suite the release
checks run (signal-only suites file in m3, below), and any fix that cannot
wait for its milestone, breaking or not. Porting a fix onto `release` is release work, not a blocker: the fix
lands on `main` and deletes its m0 quest, and the port's quest goes in m1, so
it never holds the backport it describes.
Until the `0.22.0` cut, m1 holds this cycle's in-flight additive work (improvements and
fixes that need no semver-breaking release), and m2 holds the `0.22.0` breaking release:
every change that would need one if it landed right after the cut. The
[release cut](/quest/m3/release/cut.md) waits on m2, all of m0, and
its migration audit (not m1, apart from the m1 quests its `Required`
names). m3 and m4
are later work split by priority: m3 holds what a named consumer waits on,
release execution, bug fixes in shipped code, and active correctness, formal
verification, fuzzing, simulation, agent-guardrail, and UX quality work; m4
holds benchmarks, optimizations, speculative tooling, and features nobody waits
on yet. m5 holds work gated on the outside world, or speculative work with no
named consumer. After the `0.22.0` cut publishes, the post-publication re-split PR on `main`
rewrites this root README and each milestone README to the 3-tier post-cut
roles below (`m1` internal, `m2` additive public API, `m3` breaking API and
wire, `m4` later cycle, `m5` deferred).

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works and milestone consistency): ✅ adopt a 3-tier patch-first milestone model at the `0.22.0` cut (`m0` release blockers, `m1` internal changes with no public API or wire impact, `m2` additive public API changes, `m3` breaking API and all wire changes, `m4` later cycle, `m5` deferred) so patch-safe internal hardening and fixes always finish before additive APIs, and both finish before any breaking API or wire work; move active correctness, formal verification, fuzzing, simulation, and UX quality quests from `m4` into `m3` now so the imminent `0.22.0` cut sorts them straight into `m1` ahead of `m2` and `m3` (rejected: repeating 3-tier urgency bands `m1`-`m9`/`m10`; keeping the 2026-11-05/11-09 `m1` additive / `m2` API breaks / `m3` wire / `m4`-`m6` split; pausing to wait on upstream `kixel-ai/quest` version-named milestones, filed in [kixel-ai/quest#1391](https://github.com/kixel-ai/quest/issues/1391)).

Decided 2026-12-02 (maintainer, `/quest-import` of the remaining 70 unlabeled open issues): ✅ every open GitHub issue is triaged into a quest (with the `quest` label) or closed, never left open unlabeled (superseding earlier `Leave open` deferrals in [moq-dev/moq#10292](https://github.com/moq-dev/moq/pull/10292), [moq-dev/moq#10357](https://github.com/moq-dev/moq/pull/10357), and [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178); upstream workflow fix filed in [kixel-ai/quest#1279](https://github.com/kixel-ai/quest/issues/1279)).

Decided 2026-12-01 (maintainer, `/quest-plan` of
[landing counts](/quest/m3/landing-counts/README.md)): ✅ anything in m0 blocks
every release: the cut, a release-plz patch, and a backport (rejected: only the
cut, through `cut.md` requiring m0; per-quest blockers in `cut.md` alone). A
regression or flake in a suite the release checks run, whether a release check
or a Nightly batch finds it, is filed in m0, and a maintainer accepts it by
deleting its quest with the decision recorded. The exception is a count
regression a release check pins on its candidate: it is filed only once a
Nightly batch counts the landing ([release count](/quest/m3/landing-counts/release-count.md)). A signal-only suite's failure
(Interop, quic-interop, ietf-conformance, Smoke, Cache, sizes, the OSS
scanner, the emulated legs, and the weekly tier) goes to m3 instead: Interop's
to [interop green](/quest/m3/interop-green/README.md), the rest to the open
`test-flakes-N` epic or the ci epic (narrowed 2026-12-01, `/quest-import` of
[moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164), since those
suites gate no release). Work that can only run after a release, such as archiving a mirror
once a package publishes, joins m3 or waits under `## Parked`, so it never holds
the release it waits on. The `release` branch's merge queue (to be renamed
`stable` under kixel-ai/quest's main/stable contract) and every publisher are
to refuse a release while `main`'s `quest/m0/` holds any quest, through moq's
own m0 gate in the [release checks](/quest/m3/ci/release-checks.md), since
kixel-ai/quest dropped its `quest check --release` on 2026-12-04. Kixel Quest's
`quest land` is to file a red release check, or a red Nightly batch suite
the release checks also run, in m0 (a signal-only suite files in m3, below;
a release check's count regression waits for a batch, above), as kixel-ai/quest's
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
and [SRT handshake panics](/quest/m1/srt-handshake-panics.md), which stop a
whole SRT listener (decided 2026-12-01, maintainer, `/quest-import` of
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

Test flakes are planned without asking (decided 2026-11-05, maintainer), and
where one goes depends on what found it. A flake a release check or a Nightly
batch finds in a suite the release checks run (Gate, a `Tests` lane, or
another member [release checks](/quest/m3/ci/release-checks.md) lists) is filed
in m0, as above, moving its quest there if the open epic already holds it.
Every other flake, such as one `main`'s merge queue, a local run, or a
signal-only suite finds, becomes a child of the open `test-flakes-N` epic, or
of a fresh one carrying the last epic's rules from git history when none is
open (the last, [test-flakes-5](https://github.com/moq-dev/moq/blob/bd9dc30c4d889a4a062d51df73f9d1654d049135/quest/m3/test-flakes-5/README.md), closed 2026-12-05 with no children left),
except that an Interop flake goes to
[interop green](/quest/m3/interop-green/README.md), as above. That epic lives in m3 since 2026-12-01 (maintainer, `/quest-import` of
[moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)), when
test-flakes-5 moved there. Skills that plan follow-ups plan a reported flake
without asking whether or where; the planning PR's review is the check.
