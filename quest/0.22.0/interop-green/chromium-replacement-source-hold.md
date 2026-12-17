# [S] Keep Chromium media replacement measurable through source holds

## Goal

The Chromium `replacement` case in `just test media` reliably measures the new publisher's tone on shared Linux hosts without relaxing tone, sync, or replacement deadlines and without adding retries.

Non-goals: loosening tone/sync/replacement assertions or timeouts, retrying failed media cells, or changing public API or wire behavior.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12026](https://github.com/moq-dev/moq/issues/12026).

Observed failure: a Linux run for [moq-dev/moq#11914](https://github.com/moq-dev/moq/pull/11914) failed `replacement moq-lite-06` with tone in 59 of 66 samples. The publisher fixture reported 581 ms without capture and 602 ms without encoder output at the same instant, while the publisher page saw a 495 ms animation frame with no script attributed and the player tab saw a 662 ms animation frame. The failure occurred during broadcast replacement, before the audio format and rendition cases.

Measured 2026-12-17 UTC on `main` (`8fe827517e`, 32-CPU Linux host, run through `quest gate`; [moq-dev/moq#12223](https://github.com/moq-dev/moq/pull/12223)): the failure reproduces on `main`, and host CPU scheduling is the leading explanation over blocking page code until the rerun under load below confirms it. Starvation was reproduced with `taskset` rather than a fixture delay, because the evidence points away from either page's code.

- Under load (CPU PSI some avg60 about 20%, `top` at about 0.3% idle with other gates' `rustc` on top), `replacement moq-lite-06` failed with tone in 67 of 78 samples. The player's audio stood still for about 700 ms while its audio bytes kept arriving. Both tabs logged 50-140 ms long frames, most with no script or only a few ms of script attributed, and the source logged a single 111 ms encoder hold.
- On a quiet host (CPU PSI avg10 under 1%), the same command passed: replacement 169-182 ms, fallback 109-338 ms, bound 1039 ms.
- On the same quiet host, pinning the run to two cores with `taskset` failed `live replacement plays` with `audioStalled: true`.

Cause: every gated command runs in `background.slice`, whose children have no `cpu` controller, so the kernel shares CPU per thread. Under the gate's twice-the-CPUs budget, a few-threaded real-time browser run then loses to many-threaded builds. Chromium's realtime audio threads wouldn't help, because the stalls also hit main-thread encode, decode and delivery, and the user has no `RLIMIT_RTPRIO`.

Remaining once [kixel-ai/quest#2174](https://github.com/kixel-ai/quest/issues/2174) ships per-command CPU fairness: bump the `quest` flake input to it, then rerun `just test media --media-cases replacement` and the full `just test media` (negative controls included) under load, with no retries or relaxed bounds.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: [kixel-ai/quest#2174](https://github.com/kixel-ai/quest/issues/2174) shares CPU per gated command instead of per thread; check that it's closed and a quest release carries it

## Hosts

- linux - reproduces on shared Linux Chromium runs of `just test media`

## Closes

- [#12026](https://github.com/moq-dev/moq/issues/12026)
