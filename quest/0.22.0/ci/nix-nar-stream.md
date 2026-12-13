# [XS] Confirm nix.moq.dev no longer drops NAR streams

## Goal

Nightly logs show no `disabling binary cache 'https://nix.moq.dev'` line over a
week of runs after the Worker's body resume (moq-dev/moq#9604) is deployed.

## Plan

The Worker now resumes an R2 body that fails mid-read with a ranged `get`, so
a broken stream no longer reaches Nix as a reset connection. Once deployed,
grep the week's Nightly job logs the way
[moq-dev/moq#8048](https://github.com/moq-dev/moq/pull/8048) did (14 jobs in
5 of 11 runs before). If lines remain, read the Worker's logs for `body read
failed` and `resume failed` at those timestamps: a resume cap hit means R2
itself kept failing, which the B2 move
([moq-dev/moq#9625](https://github.com/moq-dev/moq/pull/9625)) changed, and no hop in between remains to fix. That
move replaced `bucket.get` with a signed `fetch`, carrying the resume over as
a `Range` request whose answer must carry the first response's ETag and
continue at the bytes already sent ([moq-dev/moq#11471](https://github.com/moq-dev/moq/pull/11471)
dropped the `If-Match` guard, whose signature Cloudflare's subrequests broke); on B2,
a cap hit means reads kept failing on the Worker-to-B2 path, from transport errors as well as B2 responses; the logged error shows which.

Decided 2026-11-25 (maintainer, /quest-run): ✅ an agent deploys `main`'s
Worker now with this desktop's wrangler login (rejected: waiting for the B2
move's Worker deploy). Deployed 2026-11-25 from `7cab21e65b` as version
`4834140a-e633-4520-b718-27a2e7cc26bc`; an earlier deploy at 17:01Z already
followed #9604's merge, so count runs from 2026-11-26. The B2 cutover
deployed `main`'s Worker from `90eca02d19` as version
`1f8e812f-c1f0-4066-be44-565213ecb54b` at 2026-11-25 21:25Z, before the
first counted run, so every counted run reads B2 with the resume as a ranged
`fetch`.

Count the scheduled Nightly runs on `main` from 2026-11-26
(`gh run list --workflow nightly.yml --branch main --event schedule`); done
when seven show no `disabling binary cache 'https://nix.moq.dev'` line. Count
only runs whose Nix jobs got past their Nix setup step, so a run cancelled
before it substitutes anything never counts as clean. `gh run view <run>
--log` refuses a run of Nightly's size, so list the run's jobs whose Nix step
succeeded (`gh api --paginate 'repos/moq-dev/moq/actions/runs/<run>/jobs?per_page=100'
--jq '.jobs[]'`, since one page holds only 30 of a run's 100+ jobs) and fetch
each with `gh run view --job <id> --log`. A run counts as clean only when every
such job's log was fetched (found re-reviewing
[moq-dev/moq#8048](https://github.com/moq-dev/moq/pull/8048)). `wrangler tail` shows only Worker logs
and cannot confirm this.

Clean so far (1 of 7): [run 45867457463](https://github.com/moq-dev/moq/actions/runs/45867457463) (2026-11-26), 111 jobs past Nix setup,
1,700 path copies from `nix.moq.dev` across them, no disable line. For comparison, the
2026-11-24 run (before the deploy) had one job with the line.

## Scheduled

- 2026-12-03 - the seventh counted run (2026-12-02) finishes the day before
