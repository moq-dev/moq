# Browser

Measure the JS transport, CMAF, and publish/watch paths in a real browser over
real WebTransport, against a temporary relay:

```bash
nix develop --command just bench-browser
nix develop --command just bench-browser origin/main
nix develop --command just bench-browser --smoke
nix develop --command just bench-browser --scenarios media
```

With no `--scenarios`, a run covers the in-memory microbenchmarks (`micro`), this
harness's own tests, and every relay scenario below. `--scenarios` takes a
comma-separated list of `micro`, `transport`, `cmaf`, `media`, `racing` and `stats`
and runs only those: a focused run skips the harness's tests, only `micro` runs
the microbenchmarks, and `micro` alone builds no relay and writes each
benchmark's JSON without a `report.json`. An unknown or empty name fails before
anything is built, as does a base revision, `--rounds`, `--warmup` or `--timeout`
beside `micro` alone, since only relay scenarios read them.

`bench/browser/run.sh` bundles one set of pages per variant: `current`, `aa` (an
identical second bundle, so the A/A spread shows the noise floor), `copy` (one
extra copy of every received stream chunk injected into `@moq/net`, the control
that shows the suite can see a copy-heavy change), and `base` when a revision is
given. Each variant resolves `@moq/*` from its own checkout. Variants alternate
within each round, with the starting variant rotated, after one warmup round
(`--rounds`, `--warmup`).

- `transport`: a publisher page writes 160 B through 1 MiB frames, a consumer page
  subscribes and reads them all. Connection setup and fixture generation stay
  outside the timed interval, which starts at SUBSCRIBE.
- `cmaf`: CMAF fragment decode of fixed audio (50 x 160 B) and video
  (a 64 KiB keyframe and 29 x 4 KiB) fixtures. Fixture loading stays outside
  the timed interval; no encoding or network runs in that interval.
- `media`: `@moq/publish` encodes a scrolling 1280x720 canvas at 30 fps (H.264,
  2.5 Mb/s, 1 s keyframes) and `@moq/watch` plays it on a 2D canvas. After a
  warmup, a 10 s window reports published, received, decoded and presented frame
  rates, decode backlog, frames decoded but never painted, decoder queue depth,
  long tasks, and the watcher's heap slope. Frame counters are read at the
  window's edges, so decoded-but-unpainted can be off by a frame or two; decoder
  queue depth (mean, and maximum within the window) comes from a thin
  `VideoDecoder` wrapper present in every pass.
- `racing`: one page dials `Connection.connect` repeatedly, closing each session
  before the next, to measure what the WebSocket fallback's win history keeps and
  what it saves. Each URL's reconnects dial in order. From a 16 URL x 4 reconnect
  x 256 character base, dialed one at a time, the sweep varies one axis at a
  time: 1 and 128 URLs, 1 and 16 reconnects, 64 and 2048 characters, and a query
  rotated on every reconnect, as a refreshed token would be. The 128 URL shape
  dials 8 URLs at once to finish; the browser opens one WebSocket to an address
  at a time, so only its retention compares. Modes refuse WebTransport so
  WebSocket wins (`websocket`, and `alternate` with its own fallback URL), leave
  it open (`webtransport`, and `disabled` without a fallback), or refuse only each
  URL's first dial and then race twice more with it open (`sticky`). The refusal
  throws from the page's `WebTransport` constructor, as a blocked network fails,
  so the first fallback waits 200 ms. A WebSocket win skips that wait for the
  same host and port for five minutes or until QUIC wins. Each sample reports dial latency per
  reconnect and the WebSocket win fraction. After the pool's linger and a forced
  collection, a heap snapshot counts the flat strings still holding the run's URL
  marker, with their V8 object bytes and characters. A forced arm's winner is
  checked; an open race's is only reported.
- `stats`: one page holds `Moq.Connection` handles open while they do nothing
  else, to measure local send-rate sampling. Distinct reconnect loops (1, 4, 16)
  cross reservations held on each (0, 1, 4); receive-only playback of a 30 fps
  track, pooled connections inside the linger window after their last handle
  closed, four identical pooled handles (one connection, the control) and qmux
  complete the sweep. After a settle, a 2 s window (1.2 s for linger) reports
  `getStats` calls and `setTimeout` calls per second, main-thread and process
  CPU, and how many reservations hold a send-rate slice. `stats resume` releases
  and re-takes a reservation ten times, 500 ms apart, timing its first slice.
  Shipping Chromium has no `WebTransport.getStats()`, so this scenario runs in a
  second browser with `--enable-blink-features=WebTransportStats`; its `absent`
  shapes delete the method again, as shipping Chromium and Safari present it. The
  `copy` control does not run here: nothing receives stream chunks in bulk.

Costs are split by where they run. Main-thread CPU is CDP `TaskDuration` in
thread ticks; process CPU is each page's renderer (every thread, including
software decode) plus the browser's shared network service process, where
WebTransport and QUIC run, and the GPU and browser processes. Separate passes
keep instrumentation out of timed samples: a traced pass retains a gzipped Chrome
trace per workload and reports GC pauses and reclaimed JS heap; a counted pass
wraps typed-array constructors, `set` and `slice` to report JS-visible bytes
copied and allocated per payload byte during delivery, with connection setup
subtracted (for `stats`, V8's sampling heap profiler reports every byte the
window allocated, collected or not); a probed pass reads each presented
frame's painted id back to report frame delay percentiles. The `stats` call
counters are one increment per call and run in every pass. Native copies inside
WebTransport and WebCodecs are unavailable, and the report says so.

Chromium runs headless with `--disable-gpu`, so decode and rendering are
software on every host, and with background throttling disabled. A page that is
not visible fails the run. `report.json` names the relay `scenarios` that ran and,
under `micro`, whether the microbenchmarks ran before them and which, so a focused
report never reads as a full one. It keeps every raw sample with host load,
the browser version, flags and per-page environment, source revisions, a
per-variant summary, and paired per-round deltas against `current` with their
range and whether the sign held. The pairs are `current` against `base`, and each
control (`aa`, `copy`) against `current`. `BROWSER_BIN` runs an identified local
browser instead of Playwright's Chromium.

Read process CPU with its granularity in mind: Chromium reports it in 10 ms ticks,
so a sub-second transport sample carries a few percent of quantization; main-thread
CPU has microsecond resolution. The renderer's process CPU minus its main thread
is mostly software decode, compositing, and GC helper threads. On a shared host the
A/A spread is wide, so a single extra copy shows reliably in the counted pass, not
in timing; compare timing only across a change larger than the `aa` range.

Every transport frame carries its index and a patterned payload: timed passes
check sampled bytes, the counted pass checks every byte, and frame counts and an
order-independent digest must match, so skipped work cannot read as a speedup.
CMAF output is decoded and checked byte for byte in a separate call after each
phase's CPU and trace snapshots.
Crashes, wrong bytes, missing frames, a window that presents nothing, a racing
dial that fails or a forced racing arm won by the other transport, a stats
window whose reservations hold more or fewer send-rate slices than the transport
can give (every one over WebTransport with `getStats()`, none over qmux or
without it), a resume cycle that never gets its slice, or an unavailable CPU
clock fail the run; timing never does. Weekly runs
`--smoke`, which checks `current` alone, without the `aa` and `copy` controls
that only calibrate timing. Its racing sweep runs every mode and a rotated query
at 4 URLs x 2 reconnects x 64 characters. The job keeps the run directory as the
`bench-browser` artifact. `consoles.jsonl` beside `report.json` retains page
console messages and uncaught errors, including failed setup and samples. Each
entry identifies its page, role, variant, workload, round and pass; `time` is
Unix milliseconds.
Console levels do not change the benchmark's existing failure checks.

The in-memory frame, retained-history, gap ledger, bandwidth allocation, cached-group
replay, resume-history, buffered-group, and peer grant paths also run directly in Chromium:

```bash
nix develop --command bun bench/browser/micro.ts --bench frames --out .tmp/frames.json base=/path/to/release current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench drift --out .tmp/drift.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench ledger --out .tmp/ledger.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench bandwidth --out .tmp/bandwidth.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench replay --out .tmp/replay.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench resume-history --out .tmp/resume-history.json before=/path/to/main current=. aa=.
nix develop --command bun bench/browser/micro.ts --bench buffered --out .tmp/buffered.json before=/path/to/main current=. aa=.
```

Each variant uses its own workspace source and a persistent, cross-origin isolated
page, so `performance.now()` resolves 5 µs rather than 100 µs, with one full
warmup before three alternating measured rounds. `aa` must bundle identically to
`current`. The JSON preserves every CSV sample and the browser version. Replay
and resume-history also record each variant's main-thread GC count, pause and
reclaimed heap and the rows from one traced run after the timed rounds. `frames`
runs the checkout's existing `js/net/bench/frames.ts`; `drift` uses the same fixture
against every checkout, sweeping retained groups, publishers, and readers. Replay
and group setup stay outside drift timing; each parked read checks its live
payload. `ledger` uses one fixture against every checkout's internal ledger, sweeping
ascending, descending, shuffled, and rolling-expiration arrivals over the retained
gap count. It includes each arrival's expiration and coverage checks. `bandwidth`
uses one fixture against every checkout's allocator, sweeping connections,
reservations, priority tiers, idle reservations and observers. It times an estimate
change, a demand change and a ceiling change until the allocator republishes, and a
peek of every reservation, checking every grant against a reference division. Its
Rust counterpart is `just bench -- -p moq-net --features _fuzz --bench bandwidth`, and
`BANDWIDTH_COUNTS=<iterations> cargo bench -p moq-net --features _fuzz --bench bandwidth`
prints allocations and wakes per operation instead of timing.
The drift sweep includes untimed controls and timed groups whose timestamps
never decrease, independently varying publisher and reader counts and retained history.
Its `time_mode` column is 0 for untimed, 1 for millisecond timestamps, and 2
for mixed millisecond/microsecond timestamps, which exercise exact cross-scale
comparison.

`buffered` drives every checkout's `@moq/hang` container consumer with one fixture,
sweeping buffered groups against frames per group, then publishers against players.
`steady` reads each frame as it lands (its `ns_per_op` is the frame delay);
`lookahead` and `sparse` decode every group before draining them, in order or
shuffled with a missing sequence between groups; `burst` times only the arrival
that skips every buffered group once the max delay drops to zero, per skipped group.
Each case checks its exact buffered ranges, timestamp order and payloads, and that
skipped groups are closed; `gaps` and `warnings` must match between variants.

`replay` sweeps retained groups (64, 512, 2048) against subscribers (1, 8) for
monotonic, reverse, and shuffled arrivals. `join` rows time each subscriber
joining the cache and replaying every retained group; `append` rows time each of
64 arrivals fanned into every subscriber's unread backlog, landing inside the
backlog for reverse and shuffled orders. `max_us` is the slowest single operation,
the longest the event loop was held. An untimed pass first prints each shape's
`Array.prototype.sort` calls, elements and comparator visits, ahead of the timing
header so the weekly report keeps only timings as series. Every subscriber then
drains, requiring each sequence once, ascending, with its payload. Each shape then
closes its readers and track and advances its own manual clock past cache expiry,
outside timing, so completed shapes cannot accumulate through prune timers.

`resume-history` moves long-lived logical fronts across lite sessions over the
in-memory transport, make-before-break as a session draining after GOAWAY does.
It sweeps fronts, names read per route, and route count, with `stable` names
(the same ones on every route) against `churn` (new names first answered by each
route), each read by info lookup, fetch, or subscription and then closed. Once a
manual clock ages out every cache, asynchronous major collections from Chromium's
exposed `gc` run without stack heap pointers, so dead stack slots cannot pin a route
even under tracing. Chromium compiles on the main thread here
(`--no-concurrent-recompilation`): a queued background optimization job holds its
closure's context strongly, so a cold run would otherwise keep a route a hot closure
captured until the job landed. Weak references count the retired routes' sessions, transports,
broadcast handles, and delivered payload buffers still reachable. These counts are exact,
so any nonzero one in a timed or traced pass fails the run once every sample is
written, leaving a retaining `before` revision's counts in the JSON. A concluded control must release everything,
or the fixture fails. `size_bytes` is the JS heap the fronts and their serving
route hold, from Chromium's precise memory info; `serve_us` and
`read_us` include no setup. Bun's collector scans its
stack conservatively, so the fixture refuses to run there.

The browser smoke lane (`--smoke`, or `--smoke --scenarios micro` alone) runs all seven fixtures once: one build, no
warmup and no traced pass, with every correctness check still on. Drift,
ledger, bandwidth, replay and buffered also run in the weekly JS benchmark leg. Timing is
observational, with the A/A spread showing the host's noise floor.
