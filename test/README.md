# Cross-language tests

Harnesses that span more than one language or need a server. Per-language unit
tests live in the Rust, JavaScript and SDK menus and are selected by `just check`.
Run `just --list test` for the full recipe list; the table below routes common
questions to a harness. For builds and CI selection, see the
[development guide](../doc/setup/dev.md#checks-and-tests).

| Harness | Entry point | What it proves |
| --- | --- | --- |
| [interop](interop/README.md) | `just test interop --all` | clients built from this checkout interoperate; without `--all`, only Rust runs |
| [wire compatibility](interop/README.md) | `just test wire-compat` | this checkout exchanges data with published versions |
| [IETF conformance](ietf-conformance/README.md) | `just test ietf-conformance` | pinned Moxygen SUBSCRIBE and ranged FETCH cases, under the relay conformance profile, preserve subgroup-zero objects through one relay and a two-relay cluster |
| [QUIC interop](quic-interop/README.md) | `just test quic-interop` | kuic, as server and client, passes the QUIC Interop Runner against pinned quic-go, ngtcp2, quiche, and quinn |
| [registry smoke](smoke/README.md) | `just test smoke` | published packages install and interoperate; see the guide for matrix selection |
| [browser media](interop/README.md) | `just test media` | browser capture and playback deliver video and audio through publication lifecycle changes |
| HLS playback | `just test hls-player` | nightly Chrome playback with hls.js: [whole segments](video/hls.browser.ts) from the default classic playlists adapt to a bottleneck and play through a resolution change and long GOPs; with `low_latency` set, hls.js on an open link plays [part by part](video/ll-hls.browser.ts) through blocking reloads, without a stall and closer to live than `lowLatencyMode: false`; [recorded ranges](video/vod.browser.ts) play through, as do [renditions that start late](video/ladders.browser.ts) and [recorded and live GOPs longer than a segment](video/long-gops.browser.ts) |
| macOS audio priming | `just test priming-macos` | Chrome and Safari decode published AAC and Opus, and Firefox published Opus, at the capture timestamp. Requires installed Chrome, Firefox, and Safari with remote automation enabled (`sudo safaridriver --enable`). |
| WHIP and WHEP | `just test whip-whep` | Chromium and Firefox publish fake camera video through the WebRTC gateways and decode it after a relay hop |
| [transcode](transcode/README.md) | `just test transcode` | RTMP, WHIP and MPEG-TS broadcasts come out of `moq transcode` and a real gateway with the right codec, size, frame rate and lip sync |
| [failure drills](drill/README.md) | `just test drill` | relay and transport failures terminate or recover as expected |
| fault schedules | `just test fault-schedules` | simulated relays, publishers and subscribers recover from random partitions, collapsed links, relay restarts and vanished clients, and quiet relays let everything go |
| [routing simulations](route.md) | `just test route-sweep`, `just test route-bench` | prefix resolution and forwarding after failures, discovery traffic with and without viewers, and track sharing in the warm routing prototype |
| [cache oracle](../rs/moq-net/tests/integration/cache_oracle/mod.rs) | `just test cache-oracle` | nightly random scripts get the same answers from relays that cached as from ones that never did; a failure prints its shrunk script and seed |
| [mesh replay](mesh-replay/README.md) | `just test mesh-replay` | how long a mesh of real relays takes to feed every reader again and go quiet after link reopens, a crash, and a roll between the newest release and this checkout, and the control traffic each costs; the guide lists what fails a run |
| [ts](ts/README.md) | `just test ts` | the subscriber's `export ts` output is IRD-compliant |
| [native-play](native-play/README.md) | `just test native-play` | the shipped headless player follows overlapping publishers and fallback through decoded PCM on a private Linux null audio device |
| [audio-quality](audio-quality/README.md) | `just test audio-quality` | browser and native audio playout stay within budget over an impaired path |
| [video-quality](video-quality/README.md) | `just test video-quality` | each encoder backend's and transcode rung's VMAF stays above its floor, and no GoP boundary pops past its ceiling |
| [drain](drain/README.md) | `just test drain` | a JS viewer migrates off a draining relay without a dropped group |
| [soak](soak/README.md) | `just test soak` | the relay releases memory, descriptors and tasks under session and broadcast churn on Tokio and io_uring |
| [mixed-cache](mixed-cache/README.md) | `just test mixed-cache` | bulk 1:1 tracks and a 4K live fanout share an origin and an edge relay's cache, with an ample edge pool and one below the live tails: fails if any viewer, late joiner, or bulk reader loses a group or a subscription, or a joiner waits over two seconds for its first frame; reports each tier's sheds per track kind and how joiners started |
| [steady](steady/README.md) | `just test steady` | the TS passthrough chain's import, relay, and export stop growing their allocated heap after warm-up on one steady broadcast |
| [stream-credit](stream-credit/README.md) | `just test stream-credit` | a browser tab reads 300 live tracks past its ~100-stream WebTransport cap, the highest priority first, and nothing hangs |
| [Kixel links](kixel-net/client.ts) | `just test js-peers` | `@kixel/net` authenticates, tunnels both ways, follows a narrowed grant, and drains through a real relay over WebTransport and both QMux drafts |
| qmux | `just test qmux` | `@moq/qmux`, as client and as server, interoperates with the in-tree Rust `qmux` crate on every QMux draft |
| cc608 | `just test cc608` | a generated CEA-608 fixture imported as fMP4, unwrapped and CMAF passthrough, lists a `cea608` CC1 caption track in its hang catalog (with `channel`) and its MSF catalog (without), and `<moq-watch>` selecting it over moq-lite-07 draws each caption word for word while its pictures play, a roll-up row staying up through a pause with no gap reported, reading either catalog; a clip ending with its last caption still up draws it until the track's catalog `end` |
| video | `just test video` | the `@moq/browser/video` renderer paints through WebGPU and falls back to Canvas2D after losing the GPU |
| [json-properties](json-properties.md) | `just test json-properties` | both Snapshot codecs reconstruct, and both Window codecs emit the exact events for, random JSON sequences with replayable seeds |

Harnesses that stand up a relay and clients need isolated ports and processes
when run concurrently or from different worktrees. The shared
[`lib/harness.sh`](lib/harness.sh) provides that isolation.

## What a run owns

Every run owns three things and touches nothing else.

**A private run directory.** `mktemp -d` under the checkout's `.tmp/harness/`, mode 700,
holding every log, generated config, and capture. `HARNESS_RUNS` moves the root. A kept
run therefore goes away with its worktree and never lands in a small or shared `TMPDIR`.
Client builds go here too (the Python venv, the staged Go modules, the browser
page), so two runs from one checkout never rebuild a client the other is running.
Interop and wire-compat also stage their Cargo executables, headers, static libraries,
and GStreamer plugin here immediately after building, as hard links or copies across
filesystems (reflinked where `cp` supports it). Every later execution, link, and plugin
load uses these run-owned paths,
so collecting shared Cargo output cannot remove an artifact a running matrix still
needs. Binary overrides are staged too, including nested wire-compat cells.

**Reserved ports.** A port is claimed by creating a directory under
`/tmp/moq-test-ports-<uid>` (`HARNESS_PORT_ROOT`), held for the whole run, and
released on the way out. That reservation is the point: probing for a free port and then
releasing it is a race, and two runs that probe at the same moment pick the same
number. The Rust allocator starts at `HARNESS_PORT_BASE` (4500), scans up to
8192 ports through 65535 and wraps to the base. Each call resumes after the
last claim. Use `harness_ports LABEL COUNT` for a batch in `HARNESS_BATCH`. A reservation whose owner
process is gone is reclaimed, atomically, so two reclaimers cannot both win.
Replacement takes a per-port advisory file lock. The
reservation records the owner's process start so a reused PID is not mistaken
for the original run.

The reservation root ignores `TMPDIR`: shells may set different temporary
directories but share the host's ports. The user id avoids ownership conflicts in
world-writable `/tmp`. An override via `HARNESS_PORT_ROOT` must be the same for every
run sharing the network; `.github/actions/nix` sets one for the self-hosted runners,
which share a network but not `/tmp`. The root must belong to the current user and cannot be
a symlink; new roots are private. Runs by different users still need disjoint
ports.

The reservation settles contention between harness runs, not with the rest of the
machine, so each harness still refuses a port something unrelated is already
serving on. Pinning a port (`INTEROP_PORT`, `TSC_PORT`, `--port`) takes
that exact one or fails.

Every port, pinned or walked to from `HARNESS_PORT_BASE`, has to be 1024..65535
before a reservation is created. A reservation is a directory named after the
port, so the check keeps a malformed value from naming somewhere else on the
filesystem, and it refuses an unbindable number up front instead of after the
build, as a relay that never became ready.

**Process groups.** Every child is spawned as its own process group leader, and
teardown signals the group. A group catches grandchildren -- ffmpeg behind a
pipe, Chromium behind Playwright, `tsp` behind `timeout` -- including ones that
reparent, which a `pgrep -P` walk down the tree misses. A group is signalled only
until it has been waited on, so a PID the OS later recycles is never touched.

Nothing in a run is discovered by scanning the machine, so a run cannot reap
another run's relay, and cancelling one leaves the other working.

## Teardown

Normal exit, `^C`, and `SIGTERM` all run the same teardown: reap the process
groups, release the reservations, remove the run directory. Startup failure takes
the same path, so a run cancelled before its relay ever bound leaves nothing
behind either.

Teardown leaves the source tree, other worktrees and shared caches alone.
`just clean` removes build outputs and saved harness runs in this checkout only.
`just clean all` covers the main checkout and every linked worktree. Run it only
on an idle machine, since `cargo clean` during a build fails that build.

### Keeping a failure

A run that fails keeps its directory, so its logs, configs, `endpoints.txt`, and
any Playwright trace survive with the command that reproduces it. A passing run
deletes its own.

```bash
HARNESS_KEEP=1 just test interop
```

`HARNESS_KEEP=1` keeps a passing run's directory too, for when the problem is in
what the test did not assert. Either way the children are still reaped and the
ports still released: what is kept is evidence, not a live session. Remove it
with the `rm -rf` the run prints; nothing expires it for you.

In CI the harness writes under `HARNESS_RUNS`, and `interop.yml`
uploads that directory as a short-lived artifact when a job fails.

`HARNESS_RESULTS` names a JSON Lines file a harness appends one record per case to,
through `harness_result`; `interop.yml` builds its report from it. See
[interop/README.md](interop/README.md#ci).
