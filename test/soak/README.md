# Relay soak

Run `just test soak` on Linux 6.12+ with io_uring enabled. Pass `tokio` or
`uring` to run one backend. Nightly runs both through its Tests matrix and
attaches JSONL samples, the verdict and logs on failure. Set `HARNESS_KEEP=1`
to retain a passing run locally.

One `moq-bench` swarm continually replaces video/audio and chat broadcasts
while four subscribers leave and rejoin them. Both media groups and chat
messages must advance every cycle. A separate publisher stays live so a
new session can join it late each cycle. After a full group arrives we stop
the viewer process for half a second while the publisher keeps sending,
resume it and let it close its session. We sample half a second later,
at the same point in teardown each time.

The relay keeps a five-second cache window. Two Tokio threads keep the
number of allocator arenas comparable across hosts. The io_uring run adds
one worker, whose local tasks are outside Tokio's count. Its debug trace
records the new count on every change. SIGUSR1 reports Tokio's live tasks
and jemalloc's allocated and resident bytes. Heap profiles sample sparsely
(one allocation per 64 MiB on average) to limit the profiler's own growth.
The heap counters are exact regardless of that rate. The sampler also
records Linux VmRSS, open descriptors and I/O counters.

## Sensitivity

Apply any patch in [mutations](mutations/) with `git apply`, run the test,
then reverse that patch with `git apply -R`. The patches compose. Each
sample leaks 256 KiB of touched heap, one open descriptor or one permanently
pending Tokio task. The worker patch parks a local task on every accepted
connection. Check that each seeded measure says `GROWING` in its own right.

Use the first ten samples after 20 seconds, the minimum the shared judge
requires. Fit Theil–Sen slopes to that whole window. Fail above 100 KiB/s
for either VmRSS or live heap (half the injected rate at about 1.25 s per
cycle), or above zero for descriptors or either task count. Sampling after
teardown keeps those counts stable.

To recalibrate, keep the clean and mutated runs and replay the judge over
each prefix of the JSONL file with warm-ups in five-second cache windows.
On Linux arm64, 5, 10 and 15 seconds still included cache or allocator
growth above the limit in a clean run. At 20 seconds all clean runs passed
and every mutation failed with ten samples (about 32 seconds total).
