# [M] Cut and publish the prepared breaking release

## Goal

The prepared main branch reaches release with the finalized wire and intended
package versions, and the release-triggered publication jobs complete.

## Plan

Follow RELEASE.md's release procedure: merge release into main first,
then main into release using merge commits. Confirm the maintainer's cut
instruction before executing it. Right after merging release into main, set
every eligible package with `just version 0.22.0` for this cut, then one
minor up per later API or wire cut, following
[Versions](/RELEASE.md#versions), including packages that did not change. `@moq/qmux` and the Rust `qmux` crate are
exempt from that version (`version.json`), so check each against its
registry by hand: npm already has `@moq/qmux` 0.3.3 and 0.3.4, published
from moq-dev/web-transport, 0.3.5 for
[the release line's credit fix](https://github.com/moq-dev/moq/pull/8808), and 0.3.6 (2026-11-22, from
web-transport again), while `js/qmux` is at 0.3.3. Publishing 0.3.3
fails, and `workspace:^` would resolve `@moq/net`'s dependency to
web-transport's latest 0.3.x, a different API. `js/qmux` must publish above that;
the maintainer picks the version (found 2026-11-07 by the API shape audit).
Recommended 2026-11-12 (/quest-audit): 0.4.0, so a consumer of
web-transport's `^0.3` never resolves to the new API.
The Rust crate has the same collision: crates.io's newest `qmux` is 0.7.0, published from
web-transport on 2026-11-23, and `rs/qmux` is also 0.7.0 with an API break against it (`just
api-diff`, checked 2026-12-01), so `rs/qmux` publishes at 0.8.0 or higher, a minor bump like `@moq/qmux`'s,
so a dependent on web-transport's `qmux = "0.7"` never resolves to the new API. `just version` skips
exempt crates, so raise the root `Cargo.toml`'s workspace `qmux` requirement (`0.7.0`) in the same step, or
`moq-tokio` and `moq-relay` fail to resolve the path dependency.
`kuic`, `kuic-sock`, and `kongest` are exempt too, but crates.io has none of them (checked 2026-11-29; `kuic-sock` 2026-11-30), so they first publish at their own `0.1.0` with the token, kuic after `moq-crypto`. `kuic-sock` is `moq-sock` renamed ([moq-dev/moq#10066](https://github.com/moq-dev/moq/pull/10066)); `just api-diff` finds no `kuic-sock` baseline, so compare it against `moq-sock` 0.2.0 by hand. `kio` and `kio-macros` are exempt too and need the same check.
`release` published main's kio as 0.7.0 on 2026-11-30 (`26b05311bd`, `f3b3f72858`;
[moq-dev/moq#10064](https://github.com/moq-dev/moq/pull/10064)), so kodecs's `kodecs-rtmp` can depend on it,
and main's `rs/kio` is 0.7.0 too: the release-to-main merge keeps release's `CHANGELOG.md` entry and its
`0.6 -> 0.7` `MIGRATE.md` section, and `just api-diff` reports kio unchanged against 0.7.0 (checked
2026-12-01). At the cut, check kio against crates.io like the rest and bump it past 0.7.0 if it changed since.
crates.io's `kio-macros` 0.1.0 was published from kixel-ai/kio before
kio moved back ([moq-dev/moq#9770](https://github.com/moq-dev/moq/pull/9770)); set `kio-macros` above
0.1.0 if it changed, and raise the workspace `kio` and `kio-macros` requirements to
match before publishing either or a crate that depends on them.
`kodecs-opus` and `kodecs-rtmp` publish from moq-dev/kodecs on their own version lines; check that the
versions `moq-audio` and `moq-rtmp` require are on crates.io before publishing them.
Also before publishing, claim `@moq/obs` ([moq-dev/moq#8721](https://github.com/moq-dev/moq/pull/8721)) as a
`0.0.0` placeholder: npm has no entry for it (checked 2026-12-01), so `release-js.yml`'s
trusted publish would fail. Then create `@moq/obs`'s first trusted publisher, and recreate those
of `@moq/clock` and `@moq/libav` (which were claimed as `0.0.0` placeholders on 2026-11-24; `@moq/stats` and `@moq/video` were also claimed on 2026-11-24, but [moq-dev/moq#10683](https://github.com/moq-dev/moq/pull/10683) marked both private before `0.22.0`, so they are no longer published). npm expires a trusted publisher that no OIDC
exchange has validated about 48 hours after it is created, and only the
package's Settings page shows it as Expired. Revoke each existing one (`npm trust list`,
`npm trust revoke --id`; `@moq/obs` has none yet) and, for the remaining published ones (`@moq/obs`, `@moq/clock`, `@moq/libav`), run `npm trust github @moq/<name> --file
release-js.yml --repository moq-dev/moq --environment npm --allow-publish
--allow-stage-publish`, then publish within 48 hours.
Before publishing, confirm moq-dev/web-transport's release config no longer
publishes `@moq/qmux` or `qmux` (the freeze step of
[qmux-js-retire](/quest/m3/release/qmux-js-retire.md) and
[qmux-rs-retire](/quest/m3/release/qmux-rs-retire.md)): otherwise it could
publish a 0.3.x above ours, which `@moq/net`'s `^` range would pick up with
the old API. Rust
publication remains owned by release-plz. This supersedes keeping `moq-rs` at
its unpublished 0.6.0 (decided 2026-11-01). Run candidate
compatibility, draft, package, and all-language interop checks, and verify
publication outcomes. Separate artifact install proofs and package-specific
tags follow this cut. This planning PR cuts and publishes nothing.
This cut moves `release` onto the merge queue. Open the cut PR from a branch pinned at the candidate
SHA, since `main` keeps landing and each landing would drop it from the queue. The cut PR brings `queue.yml` and `queue-pr.yml` and
removes `check.yml` and `release-gate.yml`, so its own PR runs report neither `Check` nor `Release
gate`. Before queueing it, the maintainer edits the `release` ruleset (24392632) to require
`Merge queue / CI` (GitHub Actions) in place of `Check` and `Release gate`, and adds a merge queue rule
with the merge method `merge`, one entry at a time, and a 240-minute check timeout, which leaves a
release build its 170-minute limit after waiting behind `main` groups for the shared runners. If `queue-pr.yml` didn't report on the cut PR, dispatch it on `main` for the
PR's head. The queue then runs `just gate` and the cut's reporting API diff on the merge.
Decided 2026-12-01 (maintainer, /quest-run, [moq-dev/moq#9760](https://github.com/moq-dev/moq/pull/9760#issuecomment-7332772988)):
✅ the `release` queue runs `just gate` and `just api-diff --deny` (rejected: Nightly on pushes to
`release`; local checks only). Its Linux-only coverage, without the old Release gate's feature matrix,
Platform, and release dry-runs, stays until
[moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)'s `release-checks.yml` replaces
`just gate` there (decided 2026-12-01, maintainer, /quest-run,
[comment](https://github.com/moq-dev/moq/pull/9760#issuecomment-7334718431): ✅ keep this scope, with
RELEASE.md asking backport authors to run `just rs features` and dispatch `platform.yml`; rejected:
adding `just rs features` to the queue now). Then kixel-ai/dotfiles enables a `moq-release` queue watcher on nixos
(`services.quest-land.repositories`, `base = "release"`), so a dropped backport gets the fixer and
re-enqueues. Enable it only once the ruleset has the merge queue: on a base without one, the watcher
runs its own serial queue, whose branches nothing in this repository builds.
After publication, check Release remeasure and its pin-update PR, as
RELEASE.md describes. Also check that the first release-plz PR after the cut
gets the regenerated `rs/Cargo.nix` commit
([moq-dev/moq#8684](https://github.com/moq-dev/moq/pull/8684)) and passes
the `release` merge queue (`just gate`): that step has never run (found by the
[feature review](https://github.com/moq-dev/moq/pull/8764), 2026-11-14). The pipeline re-measures changed planned-break pins
and requests landing through the main merge queue.
The first release-plz PR after this cut
([#10861](https://github.com/moq-dev/moq/pull/10861)) was triggered by `kio` and
`kio-macros`, whose published sources were identical (a path-only dev-dependency
changed), and cascaded a patch bump to every crate that depends on them, so it was
closed; [#10892](https://github.com/moq-dev/moq/issues/10892) tracks making
release-plz skip a crate until its published contents change.

Status (2026-12-06): the `0.22.0` cut is published, and `phase` is `additive`.
The re-split below moved to
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md)
([moq-dev/moq#10907](https://github.com/moq-dev/moq/pull/10907)), whose
[release-and-audits](/quest/0.22.0/resplit-milestones/release-and-audits.md)
quest retires this file.

This cut carries stats epochs, so it drops
[#4810](https://github.com/moq-dev/moq/pull/4810)'s release-only wall-clock
group seed: the merge of release into main keeps main's `rs/moq-stats` and
`doc/concept/stats.md`. MoQ Pro's VOD `storage.json` moves from the same
seed to its own epoch.

This cut ships [moq-dev/moq#7234](https://github.com/moq-dev/moq/pull/7234)'s
MKV buffering fix to release, which stays exposed until then. Backport it to
`release` separately? ✅ No: defer it to the next main → release cut
(maintainer, 2026-11-03). A blanket size cap would refuse supported inputs and
miss the decoder's captured children, as
[moq-dev/moq#7718](https://github.com/moq-dev/moq/pull/7718) measured.
It likewise ships [moq-dev/moq#7708](https://github.com/moq-dev/moq/pull/7708)'s
resumed-history fix: release (moq-net 0.3.20) loses a resumed IETF reader's
cached groups on drafts 14 to 22. ✅ No backport (maintainer, 2026-11-04;
[moq-dev/moq#7815](https://github.com/moq-dev/moq/pull/7815)), so check
both fixes reach release.

Recurs once per cut (decided 2026-10-19 as once per major release; per cut,
in three kinds, 2026-11-09). The kinds, what each publishes, and which checks
each runs are in [Releases](/RELEASE.md#releases). This run is the
`0.22.0` cut: it still waits on all of m2, and it ends this cycle like a wire
cut. Once it merges into `release` and
release-plz has published every package it bumps (the API diff's baselines), a
PR on `main` sets `phase` in `version.json` to `additive` (the cut PR keeps
the old phase, so its API diff only reports its breaks) and performs the re-split the root
[questline](/quest/README.md) describes (updated 2026-12-04). Default this epic's
remaining publication and adoption quests to m1's release epic and sort m3's
other quests by kind into m1 (internal / no public API or wire impact), m2
(additive public API; no wire changes) and m3 (breaking API and all wire
changes). Then apply the prerequisite clamp to every sorted quest (publication
and adoption follow-ups included) so no quest lands earlier than its latest
`Required` prerequisite, preserving the rule that no quest requires one in a
later milestone, with one exception: post-publication install or archive proofs
whose artifacts already shipped in the completed cut (such as
`release/assets-release.md` once `0.22.0`
publishes) release into m1 subject to their remaining prerequisites, whereas
any post-publication proof (and its dependents, such as C publication requiring
the breaking FFI exporter switch) whose artifact still awaits a future breaking
cut must not sit in m3 (which `/quest/m4/cycle-cut.md` requires whole). Keep
pre-publication binding checks in m3, and place future-cut artifact proofs in
m4 gated on publication of the artifacts they verify (requiring
`/quest/m4/cycle-cut.md` unless an earlier on-demand API cut ships them) so
they never block the cut that ships their artifact. Give each wire-only or combined API+wire quest in
m3 a `## Waiting` item for `Maintainer: version.json phase = "wire"` so wire
work cannot land during `phase = "api"`. m4 stays as the later-cycle bucket, m5 stays as the
deferred bucket with its `Required` repointed to `/quest/m4/cycle-cut.md` (no
m6 is created), the root [quest/README.md](/quest/README.md) and each
milestone README's Goal and current Plan rule are rewritten for their active
post-cut roles (dated decision entries stay as history), and each audit's
recurrence names m4 and `/quest/m4/cycle-cut.md` instead of m3 and this path.

Every cut's PR removes its own path from every `Required`, which releases the
quests waiting on it, and rewrites every link to a moved path. Each cut
recurs as one of two quests, which keep their Goal, these recurrence
paragraphs, and the cut gate template with its decision:

- **The on-demand cut**, `/quest/m1/release/cut.md` in m1's release epic: an
  on-demand `additive` patch cut during `phase = "additive"`, or an optional
  mid-cycle `API` minor cut during `phase = "api"` (before the `wire` phase
  opens). It has no `Required` and a `## Waiting` item for the maintainer's
  instruction naming the cut and its kind. Any quest that waits only for the
  next publication requires it. Every cut's PR, the cycle cut's included,
  removes this path from every `Required` and re-creates it.
- **The cycle cut**, `/quest/m4/cycle-cut.md`: the breaking/wire cut that ends
  the cycle. It requires `/quest/m2/README.md` and `/quest/m3/README.md`, so it
  becomes ready only once the cycle's additive public API work (m2), breaking
  API and wire work (m3), and the cut gate in m3 have merged or been explicitly
  deferred; it has no `## Waiting`, since the maintainer opens the `api` and
  `wire` phases in `version.json` before m3 runs (after finishing or explicitly
  deferring the cycle's selected m1 work other than the recurring on-demand cut
  and post-cut follow-ups, plus m2). Within m3, API-only breaks land during
  `phase = "api"`, while wire-only and combined API+wire changes carry a
  `## Waiting` item for `version.json` `phase = "wire"` and land together only
  once `phase = "wire"` opens. [m5](/quest/m5/README.md) requires
  `/quest/m4/cycle-cut.md`: the gate that holds deferred work. The hygiene
  audits and the vendor sync's children recur behind it in m4. Its PR
  re-creates it at the same path and keeps the m5 link, so the gate holds the
  next cycle too.

The cycle cut lives in m4 because no quest requires one in a later milestone,
so it sits after m3, the last milestone it waits on; m3 can't hold it,
since a quest can't require the milestone that holds it. A milestone can't
require the cut it holds either, so m4 stays open and the gate covers m5.
The on-demand cut waits on no milestone. It lives in m1, with its
publication follow-ups (decided 2026-12-01, [questline](/quest/README.md);
rejected: m0, m3, m4). Not m0: anything in m0 blocks every release, so a cut
there would block itself, and so would follow-ups that run after it. Not m3:
the cycle cut requires m3 whole, and a cut re-created there would never let it
start. Not m4: nothing in m1 to m3 could require it. A quest that waits only
for the next publication joins m1 or later so it can require it.

Each run follows its kind (matching the `additive`, `api`, and `wire` phases in
[Releases](/RELEASE.md#releases)):

- **Additive** (`phase = "additive"`, carrying m1 internal and m2 additive
  public API work): the readiness checks, with the API diff refusing any break.
  Changed JS packages and binding wrappers take patch bumps on `main` first;
  release-plz proposes the Rust patches.
  Decided 2026-12-07 (maintainer, [moq-dev/moq#11073](https://github.com/moq-dev/moq/issues/11073)):
  ✅ run a `release-plz` dry run on the next additive cut first; if it proposes
  a minor bump because of reverted `!` commits (`#10828`, `#10316`, `#10840`),
  keep those crates on patch versions and drop the reverted changelog entries
  in the cut PR, and document this step in `RELEASE.md` (rejected: changing
  `release-plz`'s config to skip reverted breaking commits before the cut,
  since that puts more work on the critical path).
- **API or wire** (`phase = "api"` or `phase = "wire"`, carrying m3 work): first
  re-create the [API shape review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/api-review.md), the
  [feature review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/feature-review.md), the [Cargo feature
  review](https://github.com/moq-dev/moq/blob/ee835bbcde6de70c1da077e6c79134ff5131bce6/quest/m3/release/feature-flags.md) (their last versions, deleted 2026-12-05),
  and the [migration audit](https://github.com/moq-dev/moq/blob/1e1b1a12c5ca1d97c0ea5a16705f66e541cd3ca0/quest/m3/release/migrate-audit.md) (its last version) in m1's release
  epic, each keeping its recurrence paragraph, with its Goal rescoped to what changed since the last
  breaking cut and requiring nothing, and add them to the cut's `Required`.
  Then advance the shared minor with `just version`.
- **Cycle cut (wire/breaking)**, which ends the cycle: finalize any unpublished
  wire version (if the cycle opened `phase = "wire"`), then, once it merges into
  `release` and its packages are published, set `phase` back to `additive` on
  `main`, and shift the milestones: default remaining publication and adoption
  quests to m1's release epic, sort m4's quests other than
  `/quest/m4/cycle-cut.md` by kind into m1 (internal), m2 (additive public API)
  and m3 (breaking API and all wire changes), clamp every sorted quest so none
  lands earlier than its latest `Required` prerequisite (releasing proofs whose
  artifacts shipped in the completed cut into m1 subject to their remaining
  prerequisites, while keeping post-publication proofs whose artifacts still
  await a future breaking cut out of m3 and in m4 gated on the cut that
  publishes their artifact), give every wire-only
  or combined API+wire quest in m3 a `## Waiting` item for `version.json`
  `phase = "wire"`, leave m4 empty for the next later cycle (apart from
  `/quest/m4/cycle-cut.md` and any post-cut artifact proofs gated on it), and
  keep m5 as the deferred bucket. Rewrite
  the root [quest/README.md](/quest/README.md) and the Goal and current Plan
  rule of each milestone it updates to match, so no README keeps a rule from an
  older split.

The `0.22.0` cut re-creates both quests, points m5's `Required` at the cycle
cut in place of this path, and drops m4's, so m4 opens. It and each cycle cut
also re-create the cut gate in m3 from the
template below; a recurring cut-gate child that the last run re-created in
m4, such as the [vendor
sync](/quest/m3/vendor-sync/README.md), moves under it.
Only `/quest-delete` ends the recurrence.

From the 2026-10-25 pre-cut run:

- Write the moq-cli and moq-gst `MIGRATE.md` entries from the Impact section of
  [moq-dev/moq#6522](https://github.com/moq-dev/moq/pull/6522); that rename list exists nowhere else.
- Write the `moq-net`, `@moq/net`, and bindings `MIGRATE.md` entry for
  [moq-dev/moq#9529](https://github.com/moq-dev/moq/pull/9529): default `recv_group`/`recvGroup`
  delivery order flipped to newest-first (`Group Order`), which was omitted from its PR title (`!`)
  and would otherwise be missed by automated migration generation (found 2026-11-28, design-gate audit).
- Before cutting `0.22.0`, verify the `release`-line Go proxy prerequisites from
  [Go module proxy](/quest/0.22.x/go-module-proxy.md): [moq-dev/moq#9844](https://github.com/moq-dev/moq/pull/9844)
  is on `release` (`git show origin/release:sh/go/ffi-origin.sh` succeeds), `go.moq.dev`'s `@v/list`
  explicitly lists `v0.4.28` and any later mirror-only `moq-ffi` tags (so an interrupted upload whose
  `.info` already exists cannot hide a missing `@v/list` entry from a rerun of `backfill`), and
  explicit versioned verification passes (`just infra go backfill && just infra go verify --proxy direct v0.4.28`
  plus any later mirror-only tags).
  The whole `go-module-proxy` quest is intentionally not in `Required` below because its final mirror-archival
  step happens after `0.22.0`'s `moq-ffi` release publishes through `go.moq.dev`.

From [moq-dev/moq#7702](https://github.com/moq-dev/moq/pull/7702), which
merged moq-e2ee and moq-sign into moq-crypto (decided 2026-11-02, no yank):

- `rs/moq-e2ee` is gone from `main`, but crates.io's newest moq-e2ee is a
  full 0.0.25 crate published 2026-11-11 from `release`, not the code-free
  0.0.22 pointer (corrected 2026-11-12, /quest-audit). Don't merge a
  `release` branch release-plz proposal that bumps it again;
  [retired names](/quest/m3/release/retired-names.md) publishes the pointer
  above 0.0.25, with the other names this cut stops publishing.

Decided 2026-11-14 ([cut placement](https://github.com/moq-dev/moq/pull/8736),
taken by the agent under /quest-afk, for the maintainer's review): ✅ the
wire cut lives in m4 and gates m5 and m6 every cycle, while additive and API
cuts recur in m0. Rejected: one cut quest in m0 that requires m2 and m3 for
a wire cut (breaks the 2026-11-13 rule); the wire cut in m3 requiring each m3
entry by hand (a list nobody keeps current, like the hand-kept m2 list
rejected 2026-11-09); one cut quest in m4 for every kind (additive and API
cuts would rank last, nothing in m0 to m3 could require one, and every
additive cut would have to pick which links to keep); lifting the gate between
cycles (nothing marks a moment to lift it, and m5's work reaches m4 at each
shift anyway).

Cut gate template (moved here 2026-11-09 from the gate's own Plan; see the
decision below). The gate is an epic in m3, `/quest/m3/cut-gate/`, for the checks the cut needs that
break nothing: `main` is no slower than `release`, vendored code has the
upstream fixes it needs, and the hand-written `libmoq` (retired after `0.22`) is at parity with
moq-ffi. It has no work of its own and completes when every child merges. It
recurs once per release cycle, always in m3, and never re-creates itself: m3
holds it and the cycle cut (`/quest/m4/cycle-cut.md`) requires m2 and m3, so a copy made before that cut
would block it forever. Cuts earlier in the cycle do not wait on it, but each
confirms on its candidate that the gate's finished checks still hold.
Re-create its README with that Goal and this recurrence, a fresh "main is no slower than release" child with its Goal and no
measurements yet, and the [vendor sync](/quest/m3/vendor-sync/README.md)
questline that the last run re-created in the later-work milestone. Only `/quest-delete` ends the
recurrence.

Decided 2026-11-09 (maintainer, /quest-unblock): the cut, not the gate,
confirms on its candidate commit that the gate's children's results still
hold, and records that commit here. ✅ Move the recheck into the cut, and
delete the gate while it has no children (rejected: the gate requiring every
other m2 entry by hand; a /quest-plan interview). The gate had no children
left and nothing made it wait for the rest of m2, so it showed as ready, and
a candidate commit recorded then would go stale before the cut.

The [2026-10-22 release audit](https://github.com/moq-dev/moq/pull/7176)
closed with its fixes rechecked together. At source candidate
[main 487759f62a](https://github.com/moq-dev/moq/commit/487759f62a9ef39d916fe5b92df06dcff83478ce),
the focused native suites (7,697 passes), JS checks, draft checks, OBS sanitizer
suite, and all 176 configured all-language interop cells passed. At
[main 1ea4b1a2c3](https://github.com/moq-dev/moq/commit/1ea4b1a2c333527e25c8c29ee827290ed6e7d410),
`just test wire-compat` against moq-cli 0.14.10, moq-relay 0.17.10, and
`@moq/net` 0.4.7 passed every stable lite-01 through lite-06 session cell,
token, and catalog/container lane, with lite-07-wip skipped as its accepted
planned break. Dart's tests and both staged publish dry-runs passed with no
warnings. Neither main is the cut tree, and the full Linux gate was not run:
repeat these checks after the documented release-to-main merge.

The [2026-10-24 pre-cut audit](https://github.com/moq-dev/moq/pull/6707)
closed with its 37 findings' regression tests re-run together in
[moq-dev/moq#8059](https://github.com/moq-dev/moq/pull/8059). At
[main 1ae5c5f808](https://github.com/moq-dev/moq/commit/1ae5c5f808f5fb695a42dcb451611edce81802d7),
each fix's test still exists or was replaced by a later deliberate change.
These passed: the moq-net, moq-net-tests, moq-mux, moq-rtmp, moq-tokio,
moq-uring, hang, and moq-audio suites (7,027 tests, with the fuzz regression
replays), every JS package's unit tests (5,745), the `just test harness`
browser checks (48), and `just test video` (11). Nightly's harness step fails
before it reaches its browser checks, which is how two of them stayed broken
after [moq-dev/moq#7942](https://github.com/moq-dev/moq/pull/7942) until the
re-run fixed them. Run those browser checks by hand on the cut tree, along
with the suites above.

Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit):

- ✅ The cut waits on the rind 0.4 adapters
  ([moq-dev/moq#8432](https://github.com/moq-dev/moq/pull/8432)), so the
  `UnsupportedCpu` error that exists only for rind 0.3 is never published.
- ✅ The FFI's `abort_unwanted`
  ([moq-dev/moq#8897](https://github.com/moq-dev/moq/pull/8897)) lands first: it adds a
  method to an existing binding object, which the API diff counts as a
  break once 0.22 is published. Superseded 2026-11-23 (maintainer): it
  landed, and m2 deleted it before 0.22 published it.
- ✅ End-to-end encryption does not publish at this cut
  ([its own unpublished crate](https://github.com/moq-dev/moq/pull/8947)),
  so `moq-e2ee` is no longer a retired name, and the paragraph above about
  publishing a pointer above 0.0.25 no longer applies: the name is held for
  the deleted `e2ee-format.md` (now scheduled for removal in [delete-e2ee](/quest/0.23/delete-e2ee.md)). `release` still holds
  `rs/moq-e2ee` at 0.0.25 and publishes it; once the cut merges `main` into
  `release`, its copy is `publish = false` at 0.0.26. Check that
  release-plz proposes nothing for `moq-e2ee`. Superseded by [moq-dev/moq#10184](https://github.com/moq-dev/moq/pull/10184), which publishes the finished format: the cut publishes `moq-e2ee` 0.0.27.
- ✅ The hand-written C API publishes as `libmoq` 0.22, its final line,
  reversing 2026-10-25, so the
  cut gate's "hand-written `moq-c`" below reads `libmoq`, and the two
  quests for a code-free `libmoq` stub were deleted.

Decided 2026-11-20 (maintainer, /quest-plan of the pre-cut flow-control
audit): ✅ the cut waits on the credit model (`verify-credit`),
[#9210](https://github.com/moq-dev/moq/pull/9210)'s
paused-stream allowance, which merges once the model passes on it, and a bounded relay cache by
default. Rejected: cutting with flow
control unverified; landing #9210 after the cut. The
[JS frame cap](https://github.com/moq-dev/moq/pull/9283) ships with the cut only if it
lands first.

Decided 2026-11-21 (maintainer, /quest-plan of the main → release
flow-control review): ✅ the cut waits on
send-credit stalls (landed: `credit_stalls` and `credit_stalled` in session
stats, and in the relay's `Presence`), so the release that
ships the flow-control rework ships a counter for its failure mode, a
connection blocked on its peer's credit (rejected: the cut not waiting;
leaving it in m3). The peer window default
([#9329](https://github.com/moq-dev/moq/pull/9329)) ships with the cut only if it lands first
(rejected: the cut waiting on it). If it does, rewrite the
[#7624](https://github.com/moq-dev/moq/pull/7624) entries in moq-relay's, moq-tokio's, and
moq-uring's `MIGRATE.md` from its Impact section: the peer windows stay at release's 64 MiB, not 16 MiB,
and every connection's stream window stays at release's 4 MiB, not 1 MiB. `@moq/net`'s
"WebSocket receive windows match Rust" entry then says 4 MiB per stream.

Decided 2026-11-21 (maintainer, /quest-plan of the exhaustive pre-cut
full-codebase audit): ✅ the cut waits on the release-pipeline and packaging
bugs found in m0: simultaneous apt/rpm/brew tag cancellation and npm publish
propagation retries, while
[crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md) adds
`moq-vaapi` after the cut first-publishes it by token (since moved to
moq-dev/kodecs as `kodecs-vaapi`, which owns its publisher) (rejected: putting all
pipeline fixes in m1 without gating the cut; fixing only 3 publish-breaking
bugs and dropping the rest).

On the reconciled candidate, regenerate the Nix build plan with `just rs cargo-nix` after the
shared version bump. A dry run of the bump to 0.22.0 updated 52 packages and left Cargo.nix stale.
Repeat the two-relay smoke with the candidate and the last published relay. Put each binary upstream
in turn, then publish from each side, discover it from the other, fetch and compare a frame, and
observe withdrawal. All four paths passed on lite-06 with 0.17.17 and audited main at d0ce553674.
Re-run the existing cut checks on the resolved merge and version bump. After publication,
check that Release remeasure opened or updated its pin PR, as RELEASE.md describes.

From the 2026-11-20 main → release audit (main `9828a20cab` against release `381b802d9b`: 4,241
main-only and 307 release-only commits, 330 paths conflicted in a trial merge), for the
candidate:
- Keep the behavior of release-only fixes while resolving conflicts, not just their text, and
  run a test of each on the candidate: stopped-stream receive credit (`b834502dfa`, qmux 0.5.4
  and `@moq/qmux` 0.3.5), a far-ahead group sequence costing a relay nothing extra
  (`0c9ffdd7a7`, backport of [moq-dev/moq#9044](https://github.com/moq-dev/moq/pull/9044)), a
  relay restarting under its old hop ID stranding nothing (`4a9005c3c5`), a 64-bit Hop ID read
  as unknown in Rust and JS (`f48b7a066e`, `a480bba27c`), and a restarted publisher winning over
  its lingering session (`5511441a02`). List the rest with
  `git log --no-merges origin/main..origin/release`.
- Widen the two-relay smoke above: keep a reader attached through each roll, in both directions
  (last published relay to candidate and back), and check it keeps receiving the same frames
  after the roll and after a withdrawal and return.
- The 2026-12-01 readiness rehearsal (main `fdfa3c95ea` merged with release `9f19149795`: 344
  conflicted paths, 209 release-only non-merge commits) found one release-only shipped behavior that
  main lacked: release's MSF catalog size limit (`98aa7a5763`, 32 MiB), which
  [moq-dev/moq#10101](https://github.com/moq-dev/moq/pull/10101) forward-ported. Check that the
  merge keeps that port. For every other release-only fix, it found main already has the behavior,
  so those conflicts can take main's side. The tests the bullet above names still run on the
  candidate. All 28 deleted-on-main paths stay deleted.
  The merge must still keep release's published versions and CHANGELOG entries (such as moq-net
  0.3.24, moq-relay 0.17.18, `@moq/net` 0.4.8, Kotlin 0.5.3, and kio 0.7.0). It must also delete what
  merges cleanly but breaks main or duplicates its tests. That covers moq-net's release-only tests,
  which import main's deleted `mod support`
  (`rs/moq-net/tests/{announce_allocs,control_stats,fetch_from_feed,idle_cancel_refetch,idle_session,late_lower_group,relay_restart,restart_lingering,stream_credit}.rs`
  and `rs/moq-net/tests/support/production.rs`). It also covers moq-relay's top-level
  `rs/moq-relay/tests/{cluster_drain,control_stats}.rs`, which main replaced with
  `tests/integration/cluster_drain.rs` and `tests/integration/wire_stats.rs`.
  Most of the moq-net ones have no same-named test under main's `tests/integration/`, so before deleting
  one, name the main test covering its behavior or port it there. Also delete the API reports for packages main deleted
  (such as `js/flate/api/` and `js/binary/api/`).
- Decided 2026-12-01 (maintainer, /quest-run): ✅ the cut keeps main's cluster drain. Release's
  `Restart::Wait` for cluster dials ([f1e8cb6fc9](https://github.com/moq-dev/moq/commit/f1e8cb6fc9),
  from [moq-dev/moq#6423](https://github.com/moq-dev/moq/pull/6423)) holds a peer on a draining relay
  until it closes. Main replaced it with `Restart::Handoff`
  ([moq-dev/moq#8596](https://github.com/moq-dev/moq/pull/8596), whose Decisions record the
  maintainer's choice) and then deleted `Wait`
  ([moq-dev/moq#8954](https://github.com/moq-dev/moq/pull/8954)). Under `Handoff`, a peer redials only
  from a session that is already healthy (up past `backoff.healthy`, 1 s by default) when the
  GOAWAY arrives; a redial drained before it is healthy waits for the close instead. Session age
  limits how often a peer redials rather than capping the count: if a redial's GOAWAY arrives
  after the threshold (such as behind authorization slower than 1 s, while no replacement listens),
  the peer redials again, at most once per `backoff.healthy`, until the drain deadline. Cluster
  peers authorize locally in milliseconds, so in practice the GOAWAY arrives promptly, which is the
  case `tests/integration/cluster_drain.rs` covers with one redial per peer. The merge takes main's `rs/moq-relay/src/cluster.rs`,
  `rs/moq-tokio/src/connection.rs`, and `doc/bin/relay/cluster.md`, and drops release's
  `tests/cluster_drain.rs` (rejected: porting release's behavior and test to main). The cut's release
  notes say that a rollout using `[handoff]` gets the fast drain only once the dialing peers run
  0.22: a dialer from the previous release still waits on the draining relay until `drain_timeout`.
- Run Released wire compatibility (`just test wire-compat`) on the cut's candidate, or read it
  from moq's [release checks](/quest/m3/ci/release-checks.md) if they run on the candidate by then. The moq-transport matrix is Interop,
  signal only since 2026-12-01, so it runs only in the scheduled batches; read the newest
  Interop run covering the candidate's `main` commit for context, not as a gate.
- Re-check the `MIGRATE.md` 0.22 sections on the candidate: give every break merged after
  [moq-dev/moq#10757](https://github.com/moq-dev/moq/pull/10757) (including the `release`-to-`main`
  merge and the version bump) its entry, and compile-check the guides' new-side examples against
  the pinned candidate. `sh/migrate.sh` accepts these fixes until `release` ships the sections.
- Attach each result to the candidate SHA in the cut PR body, so a later push visibly
  invalidates it.

Decided 2026-12-02 (maintainer, /quest-run): ✅ `relay-lost-range-update` no longer blocks the 0.22.0 cut; it moves to m3 once its open claim ([moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176)) finishes or is released, unless that fixes it. The hang never reproduced inside moq, and its regression tests from [moq-dev/moq#10051](https://github.com/moq-dev/moq/pull/10051) stay (rejected: keeping the cut blocked until a downstream trace, whether the maintainer or an agent takes it; the trace itself stays the open claim's call).

Done in [moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176): it fixed `relay-lost-range-update`, so the quest is deleted rather than moved to m3.

Decided 2026-12-03 (maintainer, /quest-run, [moq-dev/moq#10311](https://github.com/moq-dev/moq/pull/10311#issuecomment-7367153433)): ✅ [release checks](/quest/m3/ci/release-checks.md) no longer gate the 0.22.0 cut and moved from m0 to m3's ci epic; its open claim lands whenever it is done (rejected: keeping the cut on it without the `Release blockers / Quest` job; starting kixel-ai/quest's m0-gate ahead of its ordering; unparking kixel-ai/quest's stable chain). Until it lands, `release`'s queue keeps running `just gate` and `just api-diff --deny` as decided above, and the maintainer confirms at the cut that main's `quest/m0/` holds no quest. Backports and release-plz PRs into `release` get no Released wire compatibility run on that path, so a backport touching the wire runs `just test wire-compat` by hand.

Decided 2026-12-03 (maintainer, `/quest-import` of [#10476](https://github.com/moq-dev/moq/issues/10476)): ✅ this cut publishes `@moq/libav` at `js/libav`'s version for the first time (npm has only `0.0.0` and `0.0.0-stage`, checked 2026-12-03), which makes `bun install` work on hosts without Nix again: `js/libav/build.ts` falls back to that npm tarball. After publication, check that `curl -s https://registry.npmjs.org/@moq/libav | jq '.versions | keys'` lists the cut's version, and that `js/common/release.ts` did not skip a first publish (rejected: a separate quest). `js/libav/build.ts` fetches only the exact version in `package.json`, so any later bump of `js/libav` that lands on `main` ahead of its publish reopens the gap on hosts without Nix until that version publishes. Every cut has the same window.

Decided 2026-12-05 (maintainer, "we've done enough API reviews just release it"): ✅ the `0.22.0` cut no longer waits on the API shape review ([moq-dev/moq#10380](https://github.com/moq-dev/moq/pull/10380)), the feature review ([moq-dev/moq#10382](https://github.com/moq-dev/moq/pull/10382)), the Cargo feature review ([moq-dev/moq#10381](https://github.com/moq-dev/moq/pull/10381)), or the release performance recheck; their quests are deleted, and their unfinished work, including the Nightly paired-regression triage and a fresh baseline of the cut (the cut merge's second parent) against the release it replaced (its first parent), moves to [moq-dev/moq#10768](https://github.com/moq-dev/moq/issues/10768) for after the cut (rejected: waiting for their post-m2 re-checks). The cut still waits on m2 and the migration audit. Later API or wire cuts re-create the three reviews as above.

Done in [moq-dev/moq#10757](https://github.com/moq-dev/moq/pull/10757): the migration audit finished, so its quest is deleted and the cut waits only on m2.

Stubs for this cut's top-level release notes, from the [migration audit](https://github.com/moq-dev/moq/pull/10757); the maintainer writes the copy:

- Fixed before the cut: first-party `moq_mux::Source` holders (moq-hls, `moq play`, `moq export`, `moq fetch`, WHEP, outbound WHIP, RTMP, moq-ffi) follow a cold on-demand claim onto its job ([#10521](https://github.com/moq-dev/moq/issues/10521)).
- Retired packages: the GPU and capture crates moved to moq-dev/kodecs (`rs/moq-video/MIGRATE.md`'s Retired packages), and moq-pattern, moq-flate, moq-binary, Rust moq-room, and MoQ Boy (`rs/moq-net/MIGRATE.md` and `js/net/MIGRATE.md`).

Decided 2026-12-06 (maintainer, answering the cut's asks):

- ✅ `@moq/qmux` publishes at 0.4.0 and the Rust `qmux` at 0.8.0, with the root `Cargo.toml`'s workspace `qmux` requirement raised to match (done in [moq-dev/moq#10805](https://github.com/moq-dev/moq/pull/10805)).
- ✅ The agent edits the `release` ruleset (24392632) itself, right before the cut PR queues, so `release` keeps `Check` and `Release gate` until then: require `Merge queue / CI` (GitHub Actions) in their place, and add a merge queue rule (merge method `merge`, one entry at a time, 240-minute check timeout).
- ✅ The agent opens and lands the kixel-ai/dotfiles PR enabling the `moq-release` queue watcher once the `release` merge queue exists.
- ✅ The agent lands the release-to-main merge with `--admin` as a merge commit, as part of "just release it" (done in [moq-dev/moq#10805](https://github.com/moq-dev/moq/pull/10805)).
- npm trusted publishing stays with the maintainer: `bws` holds no npm token and npm needs an interactive login. Done 2026-12-06 about 17:52Z: `@moq/obs` 0.0.0 published as a placeholder, the stale publishers of `@moq/clock` and `@moq/libav` revoked, and fresh ones (`release-js.yml`, moq-dev/moq, environment `npm`, publish and stage publish) created for all three, so `release-js.yml` must publish before about 2026-12-08 17:00Z.
- ✅ Cut anyway with Nightly and Interop red on the candidate ([moq-dev/moq#10807](https://github.com/moq-dev/moq/pull/10807)'s Validation names each job): every red job also failed on `main`'s scheduled runs the same day and is tracked or being fixed.
- ✅ The cut PR queues without a quest review record (decided for [moq-dev/moq#10807](https://github.com/moq-dev/moq/pull/10807); [moq-dev/moq#10834](https://github.com/moq-dev/moq/pull/10834) replaced it and is the cut that landed): `quest review --accept` accepts only findings of a round that ran, and none ran on the cut's diff, which is `main`'s reviewed tree; the `release` queue runs `just gate` and `just api-diff` (rejected: a full review round of the ~6,000-file diff).

## Closes

- [#10476](https://github.com/moq-dev/moq/issues/10476)
- [#11073](https://github.com/moq-dev/moq/issues/11073)
