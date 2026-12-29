# [S] Clear the backlog queued when an uplink drops

## Goal

Some video keeps flowing through an uplink drop, and the longest freeze is no worse than before [#13496](https://github.com/moq-dev/moq/pull/13496).

Boundaries and non-goals: zero public API or wire changes, without raising the arbitrary `LEAST` (`64_000` bps) floor or reserving a video minimum in the allocator.

## Plan

Decided 2026-12-25 (maintainer, closing [moq-dev/moq#13867](https://github.com/moq-dev/moq/pull/13867)): ✅ replan around draining or skipping the 85-130 KB already queued when the drop hits (rejected: raising `Budget`'s rate while draining, which was this quest's plan and failed; keeping only that PR's stall handling; accepting the longer freeze).

Decided 2026-12-25 (maintainer): ✅ reset the queued video group on uplink drop and restart on a keyframe (rejected: capping how much video can queue beforehand).

Decided 2026-12-29 (maintainer, closing [moq-dev/moq#14302](https://github.com/moq-dev/moq/pull/14302)): ✅ the queued-group reset was measured and is superseded pending investigation of the source of the excess keyframes. First investigate why `video/mid` emits about 7–7.5 keyframes/s before the uplink drop, then redesign the draining or reset fix around that root cause (rejected: raising the budget rate while draining without explaining the keyframe burst).

### What #14302 measured

The closed PR's queued-group-reset branch and quiet three-seed `cellular-step` run on `fedora` measured a mean longest freeze of 2.06 s, versus 2.02 s on `main` and the 1.35 s pre-#13496 target. Time frozen was 38.6% versus 32.2% on `main`, and frames received were 59.5% versus 66.0%. Captures are in `/home/kixelated/.t3/worktrees/bench/pr14302/out`. The run confirms that the queued-group reset alone did not recover the target, while the pre-drop `video/mid` keyframe rate needs explanation before choosing the next fix.

### What #13867 measured

On `cellular-step` (2 Mbps to 500 kbps at 10 s) in Chromium, with the moq-dev/bench `moq-js-relay` sender:

- 85-130 KB is already owed when the drop hits: 1.4 to 2 s of the new link. No send rate removes it.
- Raising `rate` to half the measured link rate changed nothing. `bytesAcknowledged` all but stalls through the freeze, so the link reads about 64 kbps, then jumps to 1.3 Mbps as the backlog is acknowledged at once.
- Holding the last clean rate through the stall didn't help either:

| Longest freeze | Seed 1 | Seed 2 | Seed 3 |
| --- | --- | --- | --- |
| Before [#13496](https://github.com/moq-dev/moq/pull/13496) | 1.22 s | 1.20 s | 1.63 s |
| `main` | 2.27 s | 2.08 s | 2.78 s |
| Second attempt | 2.47 s | 2.27 s | 2.25 s |

The host was busy, so treat these as diagnostic. Both attempts are at `refs/pull/13867/head`, and its trace replay in `budget.test.ts` is worth reusing.

### Design constraints

- Resetting a stream discards only what the browser hasn't sent. First measure how much of the backlog still waits in the page, and how much is already on the path, from `Egressed.outstanding` (`js/net/src/egress.ts`) against the congestion window.
- A reset group must read as lost, never as whole, and video resumes on a keyframe in a new group.

### Verification

- A deterministic test in `js/net` or `js/publish` replays the traced drop and shows the backlog clearing sooner than the link could send it.
- The longest freeze on `cellular-step` over at least 3 seeds is no worse than before [#13496](https://github.com/moq-dev/moq/pull/13496), and the median delay stays near `main`'s (p50 0.44-0.60 s).
- Run `just check`.

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13628](https://github.com/moq-dev/moq/issues/13628)
