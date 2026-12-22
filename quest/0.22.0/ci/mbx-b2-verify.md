# [S] Verify the shared R2 Rust cache

## Goal

Confirm Kixel Quest's shared Cloudflare R2 `mbx-public` Rust cache (after
[kixel-ai/quest#2144](https://github.com/kixel-ai/quest/issues/2144) moves it off
Backblaze B2 and re-enables conditional writes) earns its keep for the hosted
Nightly jobs on `main` (Linux, macOS and Windows), and record the numbers in the
PR that closes this:

- Nightly's Linux, macOS and Windows jobs hit what the previous Nightly
  wrote, and Windows keeps the hit rate it reached on 2026-11-14 once the
  download budget stopped binding.
- Restore plus build time on shared R2 `mbx-public` against the earlier B2
  runs, and against the 150-210s Actions restore of the ~6 GB store the cache
  replaced, from the same commit where a quiet day gives one.
- Read the shared bucket's lifecycle/expiry rule from `kixel-ai/quest` and
  count how often a Nightly job pays a rebuild for expired objects or when
  `Cargo.lock` changed more than 8 times since the previous Nightly (see Plan),
  noting whether expiry waves like 2026-11-13's reappear once conditional
  writes are re-enabled.
- Confirm B2's `503 SlowDown` throttling and manifest-overwrite losses are
  gone on R2 with conditional writes re-enabled (no separate B2 egress/503
  verification needed).
- The shared bucket's size and monthly Class A/B operations after its first 30
  days on R2 (egress is free on R2).

Use scheduled Nightly runs on `main` only (`gh run list --workflow
nightly.yml --branch main --event schedule`), never a dispatch on a branch.
Count Nightlies after `mbx-public` cuts over to R2.

## Plan

Decided 2026-11-23 (maintainer, /quest-plan on the B2 move): ✅ rewritten
from the R2 verification for B2, whose API calls are free, so request counts
no longer matter; storage and egress do. The R2 history (expiry waves, the
download budget, per-job Linux baselines through 2026-11-14) is in this
file's git history as `quest/m3/ci/mbx-r2-verify.md`.

Found 2026-11-27 (R2 teardown): B2 throttles, so request rate matters even
though requests are free. The first B2 Nightly
([run 45867457463](https://github.com/moq-dev/moq/actions/runs/45867457463))
retried 16,043 GETs on `503 Service Unavailable (SlowDown)` and still
failed 912 blob prefetches, 238 action prefetches, and 107 action lookups
after retries, plus 42 PUT retries on `500 InternalError`. Its 469 "remote
failures" were 55 on the last R2 Nightly, yet it hit as much (17,028 hits
against 16,677). The second
([run 46038678705](https://github.com/moq-dev/moq/actions/runs/46038678705))
retried 3,008 GETs and failed 110 blob prefetches, 18 action prefetches, and
11 lookups. If throttling costs hits in later Nightlies, look first at how
many prefetches the jobs run in parallel against one bucket.

Found 2026-11-28 (R2 teardown): without conditional writes, writers on B2
overwrite each other's task manifests. In one Nightly, 76 versions of the
Linux-ARM64 manifest published 4,680 distinct predictions and the last kept
2,327. It shows as a job's "not looked up" count rising while totals hold,
and is raised upstream as
[jdx/mr-boxington#1030](https://github.com/jdx/mr-boxington/issues/1030). A
"loaded, but none matched" log line has another known cause: a new
`Cargo.lock` whose first manifest came from a shallow checkout.

Decided 2026-11-24 (maintainer, /quest-run on
[moq-dev/moq#9558](https://github.com/moq-dev/moq/pull/9558)): ✅ after the
first warm scheduled Nightly on mbx 1.31.0, which ships
[jdx/mr-boxington#951](https://github.com/jdx/mr-boxington/pull/951), post
its per-OS cache summaries to
[jdx/mr-boxington#950](https://github.com/jdx/mr-boxington/discussions/950)
as the after-numbers for #951 (rejected: posting nothing upstream). If R2 had
no warm 1.31.0 Nightly before the move, use the second B2 Nightly and say
the remote changed. Reread that repository's AI policy before posting: its
CONTRIBUTING.md takes reports only from real use and requires AI disclosure,
and its AGENTS.md gives the disclosure line, which the poster appends
verbatim with its own runtime identifiers, followed by the `(Written by
<model> with <effort>)` line. Cite only logs and behavior; no source code.

Changed 2026-12-10 ([moq-dev/moq#11281](https://github.com/moq-dev/moq/pull/11281)): hosted jobs
now trade their OIDC token for Kixel Quest's shared public bucket
(`mbx-public`, same per-platform namespaces) instead of `mbx-moq-dev`.

Decided 2026-12-15 (maintainer, triage of [moq-dev/moq#12085](https://github.com/moq-dev/moq/issues/12085)):
✅ leave Backblaze B2 strictly for `moq.pro` storage and move `mbx-public`
onto Cloudflare R2 with conditional writes re-enabled
([kixel-ai/quest#2144](https://github.com/kixel-ai/quest/issues/2144)). Skip
duplicating B2 egress/503 verification and verify the shared R2 `mbx-public`
cache once `#2144` lands; on R2 egress is free while Class A/B operations are
billed, so request counts matter again (superseding the 2026-11-23 B2 note).
When posting the `jdx/mr-boxington#950` follow-up above, note the remote moved
to shared R2 `mbx-public` if not already posted.

Decided 2026-10-22 (maintainer): narrowed to hosted jobs. Since
[#6040](https://github.com/moq-dev/moq/pull/6040) the merge queue runs on a
self-hosted runner with mbx's local store, so it neither reads
nor writes the bucket.

How mbx reuses a previous Nightly: it names a Cargo build's prediction
manifest by its workspace's `Cargo.lock` digest. When a lockfile has no
manifest yet, mbx inherits one from up to 8 earlier lockfile states, found
through Git history. Without a prediction, a compilation is "not looked up".
Nightly is the only hosted writer for Windows and macOS, so after more than 8
`Cargo.lock` changes the previous Nightly is out of reach. Decided 2026-10-29
(maintainer): accept that, and count it under the rebuild item in the Goal
before asking upstream for a deeper lookback.

What the earlier R2 baseline settled:

- Windows missed about 90% of looked-up keys until
  [#8631](https://github.com/moq-dev/moq/pull/8631) raised mbx's download
  budget to 20 GiB; the
  [2026-11-14 workspace build](https://github.com/moq-dev/moq/actions/runs/43601796176/job/132468015187)
  then hit 80% (621 hits, 156 misses, 390 not looked up, 13.5 GiB
  downloaded). `mbx analyze` lists every miss on a fresh runner as "misses
  with no earlier recording", so it names no cause.
- macOS reuses earlier Nightlies through inheritance (about 1,000 hits a
  night before the 2026-11-13 expiry wave).
- Linux got full history (`fetch-depth: 0`, `filter: blob:none`) in
  [#8342](https://github.com/moq-dev/moq/pull/8342). Not looked up fell to
  near 0, but hits stayed inside each job's depth-1 range while the 5 GiB
  budget bound. Still open: whether full history now raises hits above the
  depth-1 range. Writers keep full history either way:
  `kixel-ai/quest`'s `setup-mbx` action refuses a shallow writer, since full
  history seeds a new lockfile's manifest for every later job. Measure that
  value by later jobs' hits on a lockfile's first manifest, not the writer's
  own hits; only read-only jobs could go back to `fetch-depth: 1` (found
  re-reviewing [moq-dev/moq#9753](https://github.com/moq-dev/moq/pull/9753)).
- A refused conditional put never refreshed an object on R2. On B2,
  `MBX_REMOTE_S3_CONDITIONAL_WRITES=off` caused writers to overwrite and
  restart objects' 30-day clocks (at the cost of lost manifest updates). Once
  [kixel-ai/quest#2144](https://github.com/kixel-ai/quest/issues/2144) re-enables
  conditional writes on R2, note whether expiry waves like 2026-11-13's
  reappear.

Size and Class A/B operation counts come from the Cloudflare R2 dashboard in
Kixel Quest's account, read through the maintainer's agent Chrome.

## Waiting

- kixel-ai/quest: [kixel-ai/quest#2144](https://github.com/kixel-ai/quest/issues/2144)
  moves `mbx-public` from Backblaze B2 onto Cloudflare R2 and re-enables
  conditional writes; check once `#2144` is closed and 30 days of scheduled
  Nightlies on `main` have run against the R2-backed `mbx-public` bucket (so
  both warm hit rates and 30-day R2 size and Class A/B operation counts exist).
