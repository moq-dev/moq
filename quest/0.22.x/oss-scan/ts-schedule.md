# [L] Schedule MPEG-TS slots as they are read

## Goal

MPEG-TS export memory follows the media it holds, not the timestamps, rates, or parameter sets a publisher declares, and a burst is scheduled in linear time.

## Plan

From the 2026-12-15 security scan (ANT-2026-W90WGSTC, 5UZ5CXVF, WWBBO3VH, BW7SAL23, WTGIUZZD), in `rs/moq-mux/src/container/ts/{schedule,export}.rs`:

- `lay` yields slots as they are read instead of queueing every one up to the horizon, and `index()` treats the horizon as a skip target, using the first slot a unit can really go out in (lane order and table holds included).
- Give any padded rate at least two packets per slot, for the clock and one more. Use the level's buffers when the declared HRD rate can't drain the stream.
- Charge a keyframe for its payload plus the parameter sets written before it, until the schedule sends it.
- `advance` makes one back-to-front pass carrying the forced PIDs, and the SI-copy pass after it does the same.

Don't clamp decode times to 1 s: H.222.0 allows some codecs up to 10 s of decoder delay. Output for ordinary input stays byte-identical. Add a `ts_schedule` benchmark swept over burst size. Land after [#13093](https://github.com/moq-dev/moq/pull/13093) and before [kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md) moves `schedule.rs`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-W90WGSTC.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-5UZ5CXVF.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-WWBBO3VH.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-BW7SAL23.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-WTGIUZZD.
```
