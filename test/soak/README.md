# Relay soak

Run `just test soak` on Linux 6.12+ with io_uring enabled. Pass `tokio` or
`uring` to run one backend. Weekly runs both through its Tests matrix and
attaches the run directory, including profiles and binaries, on failure. Set `HARNESS_KEEP=1`
to retain a passing run locally.

One `moq-bench` swarm continually replaces video/audio and chat broadcasts
while four subscribers leave and rejoin them. Both media groups and chat
messages must advance every cycle. A separate publisher stays live so a
new batch of four viewers can join it late each cycle. After all four receive
a group we stop the viewer process for half a second while the publisher
keeps sending, resume it and let it close its sessions. We sample half a second later,
at the same point in teardown each time.

The relay keeps a five-second cache window. Two Tokio threads, plus two QUIC
workers on Tokio or one on io_uring, keep the number of allocator arenas
comparable across hosts. On SIGUSR1, the relay sums the workers' live tasks
and reports that count alongside the main runtime's and jemalloc's allocated
and resident bytes. Heap profiles sample sparsely
(one allocation per 64 MiB on average) to limit the profiler's own growth.
The heap counters are exact regardless of that rate. The sampler also
records Linux VmRSS, open descriptors and I/O counters.

On io_uring, each worker's UDP receive and send pools grow in steps on demand.
The heap line includes their combined requested bytes (`pool_bytes`), the
bytes jemalloc charges after rounding each buffer to its size class
(`pool_allocated`), and the charge at the configured ceilings (`pool_limit`).
The judge subtracts `pool_allocated` from each live-heap sample before
fitting the slope. It fails if the pools exceed their ceiling at any sample,
including during warm-up. `samples.jsonl` keeps the raw heap and
`report.json` shows the adjusted heap and the pool peak and limit.
RSS stays unadjusted because only touched pages become resident.
For Tokio and older binaries without pool fields the full heap is graded.

## Sensitivity

Apply any patch in [mutations](mutations/) with `git apply`, run the test,
then reverse that patch with `git apply -R`. The heap patch retains
8 KiB per closed session. Run the RSS patch separately. It touches 32 KiB
of anonymous memory per session outside jemalloc, so a heap-only check
cannot catch it. The other patches leak a descriptor at admission, park a
Tokio task at teardown or park a local task on every accepted connection.
Check that each seeded measure says `GROWING` independently.

Grade the first 100 samples after 180 seconds of warm-up (about 430 seconds
in all). Theil–Sen limits are 12 KiB/s for live heap and 64 KiB/s for RSS.
Descriptor and task counts churn in a bounded band, so they fail when the
later half's lowest count exceeds the earlier half's highest. Four late
sessions every 1.5 seconds leave about 21 KiB/s of leaked heap in the
mutation. RSS includes allocator retention and varies more. The RSS mutation
adds about 85 KiB/s. Leaks below the limits, and count leaks smaller than
the band's width, can pass.

To recalibrate, retain clean and mutated runs with `HARNESS_KEEP=1`. Replay
`test/lib/growth.py judge` on prefixes of the JSONL files, varying the warm-up
from 20 to 180 seconds in 20-second steps and the post-warm-up window
from 10 to 100 samples in batches of ten.
Pick the shortest window that passes all clean runs and flags each mutation
by name at that length and every longer prefix tested for the same warm-up.
Shorter windows can miss late jumps in live heap. Check the choice against
independent runs before changing it.
