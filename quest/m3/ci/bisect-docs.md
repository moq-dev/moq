# [XS] Bench docs and Instructions stop promising Kixel Quest's bisect

## Goal

`bench/README.md`'s "Kixel Quest" section and `.github/workflows/codspeed.yml` describe what Kixel Quest still does with `kixel-metrics` (it lists each series and what regressed on its metrics page), and no longer say it opens an investigation for a regression or bisects one by dispatching Instructions on `kixel-bisect/*` branches. Anything in the Instructions workflow that exists only for that bisect is deleted.

## Plan

Kixel Quest dropped its automatic CI investigations and the regression bisect on 2026-11-30 (kixel-ai/kixel.quest commit 72f9cd41), which also deleted Nightly's `benchmarks` input quest from this tree. Found by review of the planning PR.

What still says otherwise: `bench/README.md` from line 1037 (a regression gets an investigation quest under `quest/m0/`, bisected through `kixel-bisect/<run>/<commit>` dispatches with `--allow-missing` reading skipped suspects), and `codspeed.yml`'s header and `workflow_dispatch` comments. Check each bisect-only piece of `codspeed.yml` before deleting it: the suspect-naming input and `--allow-missing`, and the per-ref concurrency comment, which may still earn its keep for manual dispatches. Kixel Quest's README at that commit describes what it still reads.

Public API: none. Wire: none.
