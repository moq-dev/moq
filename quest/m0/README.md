# m0: immediate priorities

## Goal

The operational work the `0.22.0` cut needs now: moq's release checks,
which every release candidate runs on itself before it ships or lands, fast
enough to run on every one (decided 2026-12-01), the scheduled suites they
share with Nightly passing, and the test flakes that turn them red. CI cost and `release`-line backports
that need not block the cut live in m3, including the ci epic.

## Plan

Decided 2026-12-01 (maintainer, cross-repo release model): ✅ every release candidate runs `release-checks.yml` (the nightly suites less Interop and weekly ones) on itself, ✅ batches are signal and alerts only, ✅ Interop is never a release gate, and ✅ x86_64 macOS leaves CI and release artifacts. This supersedes the 2026-11-30 rule that a red scheduled run blocks releases, and the 2026-11-29 rule below that green Interop is a cut blocker.

Decided 2026-11-29 (maintainer, /quest-run): ✅ [go-module-proxy](/quest/m3/go-module-proxy.md) and [gst-finish-late-tail](/quest/m3/gst-finish-late-tail.md) moved to `m3`, since neither blocks the cut: archiving the Go mirror waits on the next `moq-ffi` release, and the gst tail waits on its next failure. If `finish * -> gst` turns Interop red again before the cut, the gst quest moves back to m0's open `test-flakes-N` epic, since green Interop is a cut blocker. (Superseded 2026-12-01: Interop no longer blocks the cut.)

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ Kotlin moves off Maven Central to a self-hosted repository at `maven.moq.dev` on Backblaze B2, published per tag (`kt-maven-b2`, replacing `kt-ffi-maven-0428` and its Sonatype request) (rejected: asking Sonatype for higher limits; Cloudflare R2; keeping a monthly Central mirror).

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ added three `m0` cut blockers (`js-arrival-budget-steps`, `quic-ecn-prior-path`, and `queue-report-isolation`, overriding `#9659`/`#9660` to switch ruleset 2420853 to the build job's own context, since named `Merge queue / CI`), pulled `owed-group-pass-over` and `kt-ffi-maven-0428` back from `m3` as `cut.md` `Required` blockers, pulled [go-module-proxy](/quest/m3/go-module-proxy.md) back to `m0` as urgent `release`-line maintenance (its pre-cut `v0.4.28` backfill is noted in `cut.md` rather than in `cut.md`'s `Required` list, because archiving the mirror runs *after* `0.22.0` publishes `moq-ffi`), and deleted already-fixed `js-listing-synced-order`.

Decided 2026-11-28 (maintainer, /quest-run): ✅ until the `0.22.0` cut, m0
to m2 hold only what the cut or lite-07 finalization needs, plus
semver-breaking API or wire changes; every other quest moved to m3 and ships
later in a patch version (rejected: moving only m1; keeping all of m0 as an
ops bucket). The [questline](/quest/README.md) states the rule.

Here, js-listing-synced-order and release-attest-backport moved. The
interop-green and nightly epics stay as cut blockers, and
the test-flakes-5 epic stays because its interop finish-lane flakes fail the
Interop run the cut's gate runs. (Superseded 2026-12-01: the cut runs moq's
release checks, which leave out Interop; the
[interop green](/quest/m0/interop-green/README.md) Waiting item asks whether
it and test-flakes-5 move to m3.) The ci epic and repeatable-instruction-counts
moved to m3 on 2026-11-28, once their claims ended (#9837, #9574).

The release API gates (#3829..#3878) and the release that followed them are
done.

Per-session request caps landed in #4820, idle fronts in #5054, and the
lost demand-poll wake in #5091.

Routing: Wildcard landed in #4403, so a service claims the prefix it could
serve instead of enumerating broadcasts. Serving the relay's ingested-only
view (`origin::Consumer::local()`) to localhost workers belongs to moq.pro's
edge, which embeds moq-relay; it moved there on 2026-09-28.
