# [S] The release checks count what no batch has

## Goal

`release-checks.yml` calls the [batch count](/quest/m3/landing-counts/batch-count.md) suite on the candidate. It counts the range from that suite's newest tested run to the candidate, so a landing from the last batch window is counted before it ships. A regression fails the release check. The queue pins that failure on the candidate, so nothing files a quest for it: the check stays red until a batch counts the landing and files its m0 quest.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): the release checks run the count suite over its range.

- Decided 2026-12-06 in the [epic](/quest/m3/landing-counts/README.md): only batch runs advance the suite's tested history. The release check reads that history for its range's base but never records its own run, so a red release check stays red on rerun until a batch has counted the regressing landing and filed its m0 quest; settling that quest then lets the release through.
- The range is usually empty or a few landings, since a batch has typically just counted most of it, which keeps the suite inside the release checks' 20-minute target. A range that selects everything (a toolchain or pin bump) takes longer. Record its time in [release-checks-fast](/quest/m3/ci/release-checks-fast.md)'s table rather than leaving it out.
- A backport's candidate is on `release`, not `main`. Its range is the previous release's commit to the candidate, which never changes, so a regression in it fails every retry. Decided 2026-12-06 in the epic: no accepted disposition clears it (the accept file stays rejected). No batch counts `release`, so no quest is filed either: the job summary names the regressed rows, and the backport waits for a fix.

Public API: none. Wire: none.

## Required

- [Every release candidate runs moq's release checks](/quest/m3/ci/release-checks.md) - creates `release-checks.yml`, which calls this suite
- [Nightly batches count each range and bisect a regression to its landing](/quest/m3/landing-counts/batch-count.md) - the suite it calls
