# MoQ questline

## Goal

Keep the repository's living work organized as visible, versioned quests,
grouped into milestones ordered by priority.

## Plan

Milestones use version-based names ordered by `comparePaths` (natural digit
order, digits before letters), so finished version directories retire with
`quest rm` instead of shifting hundreds of files at each cut:

- [0](/quest/0/README.md) (permanent first milestone, replacing `0-urgent` and
  retired `m0`): release blockers and urgent fixes that block every release
  (broken release checks, regressions and flakes found in release-check suites
  by a release check or Nightly batch, [kuic landing-count](/bench/README.md#kuic)
  control regressions and failed counts, and fixes that cannot wait for their milestone, breaking or not).
  `quest land` currently files merge-queue `flaky/` disables into the first
  milestone in `comparePaths` order (`0`, via
  [kixel-ai/quest#1391](https://github.com/kixel-ai/quest/issues/1391)); move
  non-release-blocking `flaky/` quests out of `0` per the flake rule below. Maintainers file red release-gating suite
  blockers here manually until `kixel-ai/quest`'s `red-suites` filer ships.
  `quest land` reads the kuic push head's `kuic-landing` artifact via
  `[land.landing_checks.kuic]`. File unreported regressions or failed counts
  manually during [rollout](/quest/0.22.0/landing-counts/landing.md).
  Before queueing any cut, backport, or `release-plz` patch into `release`,
  confirm that `main`'s `quest/0/` holds no quest (see
  [Releases](/RELEASE.md#releases)). Porting a fix onto `release` is release
  work, not a blocker: the fix lands on `main` and deletes its `0` quest, and
  the port quest goes in the active fixes and velocity milestone (`0.22.0`), so it never
  blocks the backport it describes.
- [0.22.0](/quest/0.22.0/README.md) (patch-safe fixes, velocity, core
  verification, and release ports): bug fixes and regressions in shipped code,
  development velocity (CI cost and latency, local dev-loops, test pruning,
  signal-only flake tracking such as `interop-green` and `test-flakes-N`, and
  test-harness guardrails like `deny-host-wall`), the prioritized core
  verification wave (`formal-invariants`, sim sweeps/oracles, drills, soak,
  playback replay gate, JS BFS, TSan), post-`0.22.0` release wrap-up and
  recurring on-demand cuts, and `release` backport ports with no public API
  break and no wire change.
- [0.22.x](/quest/0.22.x/README.md) (patch-safe additive): additive features,
  scale, telemetry, peripherals, and remaining hardening, parser fuzzing,
  secondary verification waves, video quality, agent guardrails, recurring
  audits, relay/transport performance, and strictly additive opt-in
  default-off unpublished `-wip` wire foundations (such as the Rust
  `kixel-00-wip` MVP) with no public API break and no frozen wire change.
- [0.23](/quest/0.23/README.md) (breaking API and wire): all semver-breaking
  changes for `0.23` (public API, CLI, config, env-var, binding, and wire or
  catalog/container format breaks including `moq-lite-08-wip`, `kixel-00-wip`
  default promotion + JS/datagram completion, and MoQ `LISTEN`/`PUBLISH`), plus
  the recurring breaking-phase `audit-api.md` and `remove-deprecated-apis.md`. Blocked on `0.22.0` and `0.22.x` and parked while
  `version.json` `phase = "additive"`; opens when the maintainer finishes or
  defers selected `0.22` work (moving deferred items to `0.24` or `parked`),
  sets `version.json` `phase = "breaking"`, and removes the phase item
  under `## Waiting` and `## Required` (leaving `0.22.0` and `0.22.x` open for `release` backport
  ports, the recurring on-demand `release/cut.md`, `0.22.x`'s recurring audits,
  and signal-only flakes until `0.23` publishes).
- [0.24](/quest/0.24/README.md) (next cycle and low-priority work): benchmarks,
  speculative optimizations, tooling, and features nobody waits on yet
  (`moq.pro` `m4`-`m5`), plus the current cycle's ending cut
  (`/quest/0.24/cycle-cut.md`), recurring cycle audits, post-publication proofs
  for artifacts the breaking cut will publish, and retirements waiting on them.
  Blocked on `0.23`.
- [parked](/quest/parked/README.md) (outside-gated and speculative work): work
  waiting on the outside world or speculative ideas with no named consumer
  (`moq.pro` `m6`, `kixel.ai` `m3`), held behind the active cycle cut (each
  cycle cut PR creates its successor and repoints `parked`'s `## Required` to it
  before retiring the finished cut).

Empty `m0`, `m1`, and `m2` are retired; legacy `m3` (parked and blocked on
`resplit-milestones` so `quest-run` never starts unclassified legacy quests),
`m4`, and `m5` are being drained and retired by
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md) (decoupled
from the post-publication `0.22.0` cut PR
[moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802), which skips the
legacy re-split). Place every new quest directly in the versioned milestones
above. Every quest is clamped by both release compatibility (per
[Releases](/RELEASE.md#releases)) and `Required` prerequisites (no quest may
require a quest in a later milestone). The
[cycle cut](/quest/0.24/cycle-cut.md) holds the standing breaking-cut procedure
and the canonical versioned-milestone rollover rules, and the
[on-demand cut](/quest/0.22.0/release/cut.md) holds the additive patch cut's.

Test flakes are planned without asking (decided 2026-11-05, maintainer), and
where one goes depends on what found it. A flake a release check or a Nightly
batch finds in a suite the release checks run (Gate, a `Tests` lane, or
another member [release checks](/quest/0.22.0/ci/release-checks.md) lists) is filed
in `0`, moving its quest there if the open epic already holds it.
Every other flake, such as one `main`'s merge queue, a local run, or a
signal-only suite finds, becomes a child of the open `test-flakes-N` epic in
the active fixes and velocity milestone (currently `0.22.0`, with `0.22.x/test-flakes-6`
moving into `0.22.0` once [moq-dev/moq#11238](https://github.com/moq-dev/moq/pull/11238)
merges), or of a fresh one carrying the last epic's rules from git history when
none is open (the last,
[test-flakes-5](https://github.com/moq-dev/moq/blob/bd9dc30c4d889a4a062d51df73f9d1654d049135/quest/m3/test-flakes-5/README.md),
closed 2026-12-05 with no children left), except that an Interop flake goes to
[interop green](/quest/0.22.0/interop-green/README.md). Skills that plan follow-ups
plan a reported flake without asking whether or where; the planning PR's review
is the check.

**Recurring audits** (`audit-*.md`, `## Role` `advice`): each quest's Goal
says what it checks and its Plan holds repo-specific baselines, exclusions, and
check-first notes. The run fixes mechanical or already-decided findings in its
own PR, plus what let each class of finding in (a gate check, test, simpler
design, or an `AGENTS.md` rule proposed under `## Waiting`). Work needing its
own PR becomes follow-up quests (cross-repo work becomes issues), and each
decision the PR's own changes need goes under PR `## Waiting` with a
recommendation. The same PR plans the next run: it deletes the finished quest with `quest rm`
and creates a fresh next-run quest (or epic, for `vendor-sync/`) in the
next-cycle holding milestone (currently `0.24/`) with `## Required` on its
`cycle-cut.md` (currently `/quest/0.24/cycle-cut.md`), keeping
Goal, Role, and any standing procedures or settled decisions in Plan alongside
updated baselines, exclusions, and check-first notes (dropping only one-off run
findings and results), and setting `## Scheduled` one week out where
applicable. Breaking-phase recurring quests (`audit-api.md`, which is read-only
and files breaking quests with `Maintainer:` `## Waiting` choices instead of
editing code, and `remove-deprecated-apis.md`) follow the same `quest rm` +
recreate pattern into the holding milestone gated on `cycle-cut.md`, except
rollover keeps them in `<v+1>/` rather than moving them into `<v>.x/` so they
become ready when the next `phase = "breaking"` opens. Never move a finished recurring audit or `vendor-sync/` with
`quest mv`: `quest mv` rewrites `cycle-cut.md`'s `## Required` into the holding
milestone and forms a `quest check` cycle. Until 2026-12-11 `quest audit <name>`
shipped these prompts; `quest` v0.39.6 removed it
([kixel-ai/quest#1825](https://github.com/kixel-ai/quest/pull/1825)).

Settled backlog rules (2026-12-02 to 2026-12-10; older pre-`0.22.0` milestone
history lives in git):

- **Every open issue is triaged or closed** (2026-12-02, maintainer): never leave
  an open GitHub issue unlabeled. Conversely, quests carry settled designs only;
  defer-to-future-plan items return to GitHub issues until `/quest-plan` settles
  them (2026-12-10, maintainer).
- **`0` blocks every release** (2026-12-01, maintainer): anything in `quest/0/`
  blocks cuts, `release-plz` patches, and backports. Signal-only suite failures
  and development-velocity work go in `0.22.0` instead (2026-12-10, maintainer).
- **Two release phases** (2026-12-08, [moq-dev/moq#11169](https://github.com/moq-dev/moq/pull/11169)):
  `version.json` uses `additive` and `breaking` (no separate `api` and `wire`
  phases), matching [Releases](/RELEASE.md#releases). No quest may require a
  quest in a later milestone.

