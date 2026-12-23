# [M] Cut an on-demand patch release

## Goal

When the maintainer asks, `main` merges into `release` as an additive patch
cut that carries no public API break and no wire change, and every package it
changes publishes at a patch version under the current shared minor.

## Plan

The recurring on-demand cut of the additive phase (`version.json`
`phase = "additive"`), following [Releases](/RELEASE.md#releases). The
breaking cut that ends the cycle is [cycle-cut](/quest/0.24/cycle-cut.md),
which moves this quest into its successor fixes milestone's `release/`. A
quest that waits only for the next publication requires this one. Each run's
PR removes this path from every `## Required` (releasing the quests waiting
on it) and re-creates it here with its `## Waiting` item restored; only
`/quest-delete` ends the recurrence.

Each run:

- Confirm `main`'s `quest/0/` holds no quest (besides its `README.md`)
  before queueing.
- Merge `release` into `main` first (a merge commit with `--admin`, never
  squashed), then run the additive readiness checks in
  [Releases](/RELEASE.md#releases) on the candidate: the API diff with
  `--deny`, `just test wire-compat`, package dry-runs, draft checks,
  all-language interop, the smoke clients, and the kuic hardware comparison
  when the cut falls within `rs/kuic/AGENTS.md`'s measurement scope. Attach the
  report-only relay instructions comparison against `origin/release`
  (`just bench-profile instructions` for `chat` and `fanout` at 2 and 16
  workers), which has no pass/fail threshold. Do not run `just version`.
  Changed JS packages and binding wrappers take patch bumps on `main` before
  the cut PR; release-plz proposes the Rust patches on `release`.
- Open the cut PR from a branch pinned at the candidate `main` SHA, attach
  each result to that SHA in its body, and land it through the `release`
  merge queue.
- After publication, check **Release remeasure** and its pin-update PR, and
  that every bumped package is on its registry. `js/libav/build.ts` fetches
  only the exact `@moq/libav` version in its `package.json`, so check that
  version is on npm too.

Decided 2026-12-07 (maintainer,
[moq-dev/moq#11073](https://github.com/moq-dev/moq/issues/11073)): ✅ run a
`release-plz` dry run (`just release-audit <sha>`) on the next additive cut
first; if it proposes a minor
bump because of reverted `!` commits (`#10828`, `#10316`, `#10840`), keep
those crates on patch versions and drop the reverted changelog entries in the
cut PR, and document this step in `RELEASE.md` (rejected: changing
`release-plz`'s config to skip reverted breaking commits before the cut,
since that puts more work on the critical path).

## Waiting

- Maintainer (action): ask for the next on-demand patch cut once the fixes waiting on publication are worth shipping; the cut never starts on its own, and the run that executes it restores this item when it re-creates the quest
- moq-dev/moq: 0.22 release audit revert PRs [moq-dev/moq#13273](https://github.com/moq-dev/moq/pull/13273) and [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279) merge before cutting so reverted `0.22.x` APIs do not publish. Check: both PRs are merged on GitHub.

## Required

- [Share payload timing for created tracks when serving metadata separately](/quest/0.22.0/created-track-share-payload-timing.md) - unreleased `serve_meta` / `serve_timestamps` must scope to on-demand tracks before the next additive patch cut publishes them
- [Read LL-HLS open timed segments through one open-ended subscription](/quest/0.22.0/ll-hls-open-segment-subscription.md) - unreleased PR `#12733` regressed LL-HLS open-segment fetching to one upstream request per audio group; fix it before the next additive patch cut publishes `#12733`

## Closes

- [#11073](https://github.com/moq-dev/moq/issues/11073)
