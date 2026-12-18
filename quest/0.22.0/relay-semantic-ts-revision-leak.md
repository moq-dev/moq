# [M] Eliminate moq-relay heap leak per semantic TS PMT/SDT revision

## Goal

Eliminate the ~31 KB-per-revision heap leak in `moq-relay` during semantic MPEG-TS PMT/SDT revisions so `just test steady --semantic` stays flat at default 10 s (and 2 s) revision periods, and remove the `--revision-period 25` `TODO(#12394)` workaround from `.github/workflows/suite-tests.yml`, `sh/gh/queue.test.ts`, and `test/steady/README.md`.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12394](https://github.com/moq-dev/moq/issues/12394) (found by the semantic `test/steady` soak in [moq-dev/moq#12370](https://github.com/moq-dev/moq/pull/12370)).

Baseline Theil-Sen slopes over jemalloc `allocated` on `ffmpeg | revise.py | moq import ts -> moq-relay -> moq export ts` (Lite-07, 60 fps all-intra + AAC, PMT toggling an empty async KLV track on PID `0x1FF0` + SDT service rename):

- No revisions: relay `+0.12 KiB/s`.
- 10 s revision period: relay `+3.1 KiB/s` (`+2.9 KiB/s` over 600–900 s), import/export flat.
- 2 s revision period: relay `+15.1 KiB/s` (26.6 -> 33.4 MiB over 480 s), linear in revision rate (~31 KB/revision).
- `jeprof --cum --base` across the 2 s run attributes 13.1 MB of growth to `read_uni_header` / `poll_accept_uni` / `poll_lease` / `poll_take` (5.0 MB), `poll_forward_drop` / `poll_drop_probing` (2.5 MB), and `subscribe` / `resolve` / `reserve` (1.5 MB), pointing to retained uni stream / group / track state on tracks touched each revision (catalog, `.si`, or the toggling KLV track).

Guidance:

- Reproduce with `HARNESS_KEEP=1 REVISION_PERIOD=2 just test steady --semantic --version moq-lite-07 --allocator jemalloc` and inspect the retained `jeprof` dumps to pinpoint which track/group/subscription state is retained per revision.
- Fix the leak in `moq-net` / `moq-relay` and add a focused unit/integration regression test asserting bounded retention across repeated track/catalog revisions.
- Remove the `--revision-period 25` `TODO(#12394)` workaround in `.github/workflows/suite-tests.yml`, `sh/gh/queue.test.ts`, and `test/steady/README.md`, and verify `just test steady --semantic --version moq-lite-07 --allocator jemalloc` passes at the default 10 s period (and stays flat at 2 s).

Public API: none. Wire: none.

## Hosts

- linux - reproduces with `just test steady --semantic --allocator jemalloc` and `jeprof`

## Closes

- [#12394](https://github.com/moq-dev/moq/issues/12394)
