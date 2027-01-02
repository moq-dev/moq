# In-tree interop test

Cross-language interop test that builds every client from **this checkout**
and runs them against each other.

This is the in-tree companion to [`test/smoke`](../smoke).
That suite installs each client from its public package registry (crates.io, PyPI,
npm, ...) to catch *packaging* breakage in a release. This one builds each client
from the workspace source (`cargo`, `bun`, `uv`, `cc`) to catch *interop*
regressions before anything is published. No apt/brew/npm/PyPI, and no
distribution-mechanism matrix.

It stands up a `moq-relay`, then for each publisher language publishes an H.264
broadcast and confirms every subscriber sees data flowing before the timeout.
Before a media or swapped-tone round, `interop-ready` waits for the exact
broadcast announcement at the subscriber relay, then closes without pulling
tracks. Subscribers get one attempt. The missing and denied publisher controls
start subscribers directly so they still test the absence of media.

Most subscribers check for a non-empty video frame. The browser additionally verifies
WebCodecs output painted to a canvas and drives the player's pause/resume controls.

The native JS tail lanes also resolve on-demand claims on lite-07, under Node
and Bun over WebSocket and WebTransport. Fresh readers request or follow the
claim's own path and child paths. A reader-first case checks that an absent
request ends while its follower waits for the publisher to arrive. A browser forwards
nothing and knows no node, so every request `@moq/net` sends names Node ID 0, leaving the
relay to pick the claim's node: these lanes are where a relay answers that end to end,
since a Rust client always names one.

Every publisher also sends an Opus tone, one sine per channel, and every subscriber
decodes it. Python and C++ send a mono 440 Hz tone; the rest send 440 Hz left and
660 Hz right, so a channel swap fails too. The Rust CLI imports it from ffmpeg in
fragmented MP4, as both an Opus and an AAC rendition, so AAC import and decode cross
every subscriber (the wire-compat lanes send Opus alone; see
[Released wire compatibility](#released-wire-compatibility)). The browser decodes the picture
and the tone from a looping file through `<moq-publish>`'s file source and encodes both, rather
than capturing Chromium's fake camera and microphone: those run on timers that skip a late tick,
so a runner short of CPU splices the captured tone with no timestamp gap. The Python, Go, Kotlin, Swift, and
C++ clients encode it through `moq-ffi` at a 2.5 ms
frame duration, so the matrix covers the FFI audio path with a non-default codec config.
Each subscriber decodes every audio rendition with what it already has: moq-audio for Rust (the
`interop-audio` client, since the CLI has no PCM output), `moq-ffi` for Python,
Go, Kotlin, Swift, and C++, `libmoq` for C, `decodebin` on each `audio_N` pad for GStreamer, and
the libav WebCodecs fallback (`@moq/libav`) under Node and Bun. Each writes the first
600 ms of PCM and frame timestamps of each rendition, named by its codec, for
[`tone.py`](tone.py), which requires the
publisher's channel count, contiguous timestamps, and each channel's tone carrying
most of its energy by a Goertzel filter. A garbled decode (wrong channel order or
sample rate), silence, a timestamp gap, or a rendition left undecoded fails the cell.
Each publisher's tone starts at timestamp zero, so `--phase` also holds every
rendition's tone to its timestamps within a sample, which fails a decoder that keeps
or drops the wrong Opus pre-skip or AAC priming. It skips the browser publisher, which stamps its file
from its own page clock, the native-JS subscriber, which leaves the pre-skip to the
player as WebCodecs does and stamps milliseconds, and GStreamer's AAC, whose `faad`
decoder reads the priming a frame early. The browser plays each rendition in a page
of its own, the player pinned to it by `controls.audio.target`, and runs the same
filter on each channel of the player's audio graph. A negative control then has the
Rust CLI swap its channels' tones, and every subscriber must refuse every rendition
as the wrong tone, not fail some other way. `interop.sh` is the one place the tones
and each publisher's codecs are chosen.

The normal run also checks a finite raw track through the relay. Its publisher
announces end 4 before writing four 256 KiB groups; the reader verifies every byte,
exactly groups 0 through 3, and a clean end at 4. Rust-to-Rust always runs. Selecting
native JS adds both Rust-to-JS and JS-to-Rust under that runtime, so `--all` covers
Node and Bun. The FETCH round crosses Rust and each selected native JS runtime as both
publisher and subscriber. Each reader fetches group 1 of a finished track, requires exactly
its three objects, each with its own bytes, and closes under the relay idle-out check. Each native JS runtime also serves
that FETCH to all three subscribers from history (`CLI FETCH history`): its publisher writes only group 3 live and answers
groups 0 through 2, which it never cached, from an in-memory responder on `track.requests()`.
Both lanes run on moq-lite and every supported IETF draft. On moq-transport the relay
fills its miss with a single-group FETCH to the publisher.

A late-join lane runs Rust-to-Rust and Rust/Node/Bun in both directions. The publisher
writes the first two objects of group 0 before any subscriber exists and leaves the group
open. The subscriber joins at the latest group, as a player does, and reports once it has
read those two objects; only then does the harness release the rest of the group and
group 1. A join that skips the head cannot pass by racing the publisher. On
moq-transport the subscription starts after Largest Object, so the relay does not replay
the group on it: a subscriber, Rust or JS, and the relay toward its publisher, recover the
head with a joining FETCH on draft 18 and a fill from draft 20.

`--tail` runs the FETCH round, the late joins, the lite-07 delivery lane, and the five finite-tail lanes. The
wire-compat lanes, which swap in released relays and clients, skip them.

A lite-07 delivery lane runs Rust-to-Rust and Rust/Node/Bun in both directions, one
subscriber session through the relay. The publisher serves a millisecond track whose groups
start every second and end at the next (`GROUP_END`), four frames each whose payload is its own
timestamp, with one group retracted and the newest declaring no end, so no wall clock ages it
out before the latest join reads it, beside an untimed compressed track and a datagram track.
The subscriber checks, in order: the TRACKS listing and every listed info field; a `Time` range
naming the groups containing both ends; two ranges of their own priority and order; one group
fetched by its exact start; a bounded range across the retracted group, which ends only once
`SUBSCRIBE_SKIP` accounts for it; the latest group; a bounded live join reaching back by its
max age; a live join following the live edge; a `SUBSCRIBE_UPDATE` retuning it and adding a history range; an explicit refresh, which
the publisher answers with a new group; the listing's removal and finishes; and the declared
end. Every frame's timestamp and payload is checked. The subscriber's `live`, `tracks`, and
`end` lines step the publisher, so no step races a timer. See
[`clients/rust/lite07.rs`](clients/rust/lite07.rs).

On lite-07, Node and Bun also replace tracks in a claimed broadcast through the
relay over WebSocket and WebTransport. Pre-connected readers subscribe immediately
after each replacement while an existing reader resumes. The case also repeats the
automatic failed-source lifecycle 64 times. A missing-group FETCH
crosses both hops with the unlimited subscriber budget, checking its optional
millisecond encoding at the safe-integer boundary.

The finite clients keep their session alive until the harness acknowledges the
reader's complete clean end over stdin, so a lane tests delivery rather than
shutdown. No sleep stands in for drain completion. A missing group, error, or
stall fails the lane; the timeout only bounds failure. QUIC on localhost rarely
reorders, so the ordering race remains covered by transport unit tests.

The in-tree matrix also has a `finish` case. `just test interop --finish --all`
runs it alone. Readers establish their sessions first, then wait on a private
stdin barrier without subscribing to media. Each publisher imports ten nonempty
H.264 frames in one GOP (the browser encodes the same finite fixture), finishes
all media and its catalog, and keeps the broadcast available for late readers. Only
then does the runner release readers. They require all ten frames, natural media
and catalog EOF, and the exact broadcast's announcement END. After the
publisher's linger expires, it announces a separate untimed health
track. Reading its payload and clean EOF on the original session proves that
withdrawal was not a transport shutdown. The final FIFO acknowledgement permits
teardown only; it never ends the linger. The binding publishers linger for ten seconds before closing the broadcast.

GStreamer checks the late tail alone. `moqsrc` keeps watching a finished
broadcast, since an announcement means online/offline, so it has no end,
withdrawal, or session to report. It joins once the broadcast has finished and
requires exactly ten nonempty video buffers; its cell passes with the end check
marked N/A. The newest group never ages, so the tail survives however late
`gst-launch` starts; it still subscribes with a max delay of its whole read
phase, so the cell tests delivery rather than its budget. A
pinned moq-transport pass records the case as skipped: moq-transport is a
compatibility layer, and a finished broadcast's late tail between our own
clients is not planned work.

The runner releases a publisher's teardown only once every reader it started
exited cleanly with its marker, so one failed reader fails the whole row. Each
failed cell names its own cause, or the reader or publisher that failed its row.

Every client closes its session on the way out: publishers stop when their input
ends (the browser on SIGTERM), and subscribers close once they have their frame.
After each publisher's round, the harness waits for the relay to log the close of
every connection the round opened, and fails the round for any connection the relay
timed out instead. A client that stalls and reconnects therefore fails, rather than
passing as a slow cell, even when the idle-out lands after its cell finished. The
check covers runs built from this checkout; the wire-compat lanes, which swap in
released relays and clients, skip it. The same runs also fail for a publisher still
up 10 s after its stop (the CLI imports with `--linger 0s`, so it closes on EOF),
and for any log line saying a `track::Producer` was dropped without `finish()`.

Whenever the browser subscriber is in the run, the matrix ends with a close-code
case: Chromium dials the relay with a token its public rules refuse, and
`WebTransport.closed` must carry the relay's code and reason. A WebSocket-only
`Connection` never reports the refused session as connected, since the relay
never accepted its credential, and must stop at it without redialing and
publish the same session error. Chromium treats a
server's HTTP/3 control stream ending as fatal, so a server that ends it under
the close capsule loses both; no Rust peer is that strict.

`just test media` is a separate, browser-only run that asks a harder
question: is the media a viewer gets actually advancing and in sync, and does the
player survive the publication lifecycle. See [Media QA](#media-qa).

## Clients

| Client | Source under test | Built with | Roles |
|---|---|---|---|
| Rust | `rs/moq-relay` + `rs/moq-cli` (+ `rs/moq-interop`'s clients) | `cargo build` | publish (video + audio) + subscribe |
| Python | `py/moq-rs` (+ `rs/moq-ffi`, import `moq`) | `uv build` wheels (maturin + hatchling), installed into a venv in the run directory | publish (video + audio) + subscribe |
| Go | `go/wrapper` (+ `rs/moq-ffi`, import `moq-go/moq`) | `sh/go/stage.sh` (uniffi-bindgen-go) + `go build` | publish (video + audio) + subscribe |
| Kotlin | `kt/moq` (+ `kt/moq-ffi`) | `sh/kt/generate.sh` + Gradle JVM application | publish (video + audio) + subscribe |
| Swift | `swift/Sources/Moq` (+ `rs/moq-ffi`) | `swiftc` + host shared library | publish (video + audio) + subscribe |
| C++ | `cpp/moq` (+ `rs/moq-ffi`, `find_package(moq-cpp)`) | `cmake` build + install of `cpp/moq` (uniffi-bindgen-cpp), then `cmake` for the client | publish (video + audio) + subscribe |
| Browser | `js/watch` + `js/publish` | `vite build` + headless Chromium (Playwright) | publish (video + audio) + rendered playback |
| Native JS | `js/net` + `js/hang` + the npm `@moq/web-transport` polyfill | `node` and `bun` | subscribe |
| C | `rs/libmoq` | `cargo build` + `cc` | subscribe |
| GStreamer | `rs/moq-gst` (`moqsrc`) | `cargo build` + `gst-launch-1.0` | subscribe |

The native JS, C, and GStreamer clients subscribe only by choice
(publishing media needs an encoder the native JS runtimes lack, the C client is
intentionally minimal, and `moqsink` publishing needs request-pad muxing this
client doesn't drive). Rust, Python, Go, Kotlin, Swift, C++, and the browser publish.

The Rust, C, and GStreamer rows build in one `cargo build`, so their shared
dependencies compile once; a compile error there fails the whole run.

The Go client builds against the modules `sh/go/stage.sh` assembles from
this checkout: `moq-ffi` compiled for the host, bindings regenerated with
`uniffi-bindgen-go`, and the `go/wrapper` module wired to them by a `replace`.
That is the same staging `just go check` uses, so this cell covers the Go
wrapper end to end rather than only compiling it. A shell without
`uniffi-bindgen-go` (the nix devShell ships it) marks the cell unavailable.

Kotlin and Swift both regenerate UniFFI bindings from the local host library.
Gradle includes the Kotlin application only for the interop build and installs
its launcher and jars in the run directory. Swift compiles the generated
`MoqFFI` module and the wrapper separately and links the host library directly,
so the same Linux runner can exercise the Swift wrapper without an XCFramework.

The C++ client builds against the package the way an external project would:
`interop.sh` configures, builds, and installs `cpp/moq` into the run directory,
then builds `clients/cpp` with `find_package(moq-cpp)` pointed at that prefix. A
shell without `cmake` or `uniffi-bindgen-cpp` (the nix devShell ships both)
marks the cell unavailable.

The GStreamer client builds the `moqsrc` plugin from `rs/moq-gst` and points
`GST_PLUGIN_PATH` at it, then reads a broadcast with
`gst-launch-1.0 moqsrc ... ! filesink`, decoding each `audio_N` pad through `decodebin`.
The plugin dynamic-links the host's GStreamer, so this cell needs `gst-launch-1.0`
plus the core plugins, `opusdec`, and an AAC decoder (`fdkaacdec`, `avdec_aac`, or
`faad`) on the system.
The `nix develop` shell ships them; a bare shell without GStreamer marks the cell
unavailable rather than failing it.

The `@moq/web-transport` polyfill is the one dependency that comes from npm rather
than this checkout: it's a prebuilt NAPI QUIC/HTTP3 addon, not part of the moq
source tree. Everything else (`@moq/net`, `@moq/hang`, ...) resolves to the
workspace packages, because the JS clients here are bun workspace members.

## Auth

The relay verifies tokens through `moq auth serve` with a key generated for the
run; nothing is anonymous. Each publisher dials with a token for its broadcast's
subtree and each subscriber with one to read it, so every cell also covers the
`?jwt=` URL path in every client.

Clients that print the grant the relay sent back over AUTH, as an
`auth granted publish=[...] subscribe=[...]` line, must report exactly what
their token implies: the Rust CLI (a `moq_net::auth` debug log), the Python,
Go, Kotlin, Swift, and C++ clients (read through moq-ffi before they start), and the native
JS subscribers. A cell whose grant is missing or wrong fails even when media
flowed. libmoq's frozen ABI and GStreamer expose no grant, and the browser's
shared connection keeps its session private, so their cells check media alone. AUTH is only on the work-in-progress
moq-lite-07, so the printing clients dial `moq-lite-07` alone and a printing
client that reports nothing never got its grant. The native JS subscribers dial
WebTransport alone and offer it there. The rest keep
their defaults, so the matrix also crosses versions through the relay, which
accepts both.

After the matrix, each publisher whose withholding the harness can read (Rust,
Python, Go, Kotlin, Swift, and C++, which log moq-net's error) runs once more with a token that
excludes its broadcast. It must log an error naming the path without losing its session, and
every subscriber must time out. The Rust CLI must then exit non-zero naming the path too. The
browser publisher withholds as well, but its driver reports no error to read.

Every cell checks that AUTH\_OK delivers its token's grant as minted: a
publisher and its subscribers are granted their broadcast's prefix, and the
withheld publisher `interop-allowed`, a prefix that does not cover its
broadcast.

## moq-transport

`--versions` runs the matrix and the tails once per version, against the same
relay. `auto`, the default, is everything above. Any other version pins every
client in its pass to offer that version alone, and `ietf` expands to the even
drafts `moq-transport-18` through `moq-transport-22`. A pinned pass keeps the
media cells, the relay close check, the CLI FETCH round, the late joins, and the
finite tails. The grant, refusal, close-code, and drop cases are moq-lite's and run in
`auto` alone.

The relay logs the version each connection negotiated, so every round in a
pinned pass also fails its `negotiated version` case when any connection it
opened landed on another one, such as a client silently falling back to
moq-lite. The relay names no client, so a fallback fails the round rather than
one cell. The tails check their own connections, so a fallback fails the lane.

The in-tree control lanes also run with `--tail`:

- Four untimed 900-byte datagrams cross the relay in both directions between Rust
  and each native JS runtime. The subscriber acknowledges resolved metadata before
  sending begins, then acknowledges each packet, so this checks framing and bytes
  rather than best-effort burst capacity. The publisher stays open until the read is
  acknowledged, keeping a reliable track end from overtaking the datagrams.
  The `auto` pass also sends them from a moq-lite-07 Rust publisher to a
  moq-transport-22 subscriber (Rust and each native JS runtime), which the relay
  serves from the datagram track it asks its lite-07 upstream for once the stream
  track is not found. These mixed-hop cells skip the version-log check.
- A JS wire requester gets the Rust publisher's exact largest location through
  TRACK\_STATUS on every draft. Rust also queries the JS publisher's
  non-default priority before subscribing, when the answer can describe a track.
- On drafts 18, 20, and 22, a Rust GOAWAY names a second WebSocket endpoint serving
  the same publisher identity. The JS reconnect loop retains its reader across the
  move. A separate read through the replacement proves it serves data before the
  original transport is cut; only the replacement can deliver the final group.
  The reverse JS-server-to-Rust-client case uses a marker broadcast excluded from
  the old endpoint's scope, then cuts that endpoint before publishing the final
  group. Both directions use the original publisher stream.

The standalone control endpoints use OS-assigned ports and production QMux,
SETUP codecs, and request sessions. They verify their negotiated version directly.
The datagram and query lanes through moq-relay use their usual version-log check.

The tails change shape on moq-transport: moq-net subscribes there from the
largest group, not from a requested range, so a tail reader started before the
publisher's groups may begin past group 0. The tails take any contiguous run of
groups through group 3, each verified byte for byte, and still require the clean
end at 4.

The browser pins through the `versions` attribute on `<moq-watch>` and
`<moq-publish>`, and GStreamer through the `versions` property on `moqsrc`.

## Running locally

You need the workspace toolchain on `PATH` (cargo, ffmpeg, bun, uv, go,
uniffi-bindgen-go, JDK, Gradle, swiftc, cmake, uniffi-bindgen-cpp, a C/C++ compiler).
`nix develop` provides the workspace tools and the matching Playwright Chromium.
The Swift client loads swiftc on demand from the flake on Linux and uses Xcode on macOS.

```bash
# Default: rust publishes, rust subscribes (a fast sanity check).
just test interop

# Full matrix: rust/python/go/kt/swift/cpp/browser publish and everyone subscribes.
just test interop --all

# The same without the frozen Go, Kotlin, and Swift bindings or GStreamer, which Nightly covers.
just test interop --active

# Add clients to Rust, or to --active, on every axis they support.
just test interop --with python,c

# Pick your own axes:
just test interop --publishers rust,python --subscribers rust,c,js-native-bun

# Test clients affected since a base, including staged and unstaged changes.
just test interop --changed origin/main

# Print what a run would select, without building or running it.
just test interop --changed origin/main --print-scope

# Run the full matrix and tail cases sequentially to diagnose timing or load.
just test interop --all --serial

# CLI FETCH close, late joins, and finite track tails only: Rust-to-Rust and Rust/Node/Bun in both directions.
just test interop --tail

# The full matrix once per even moq-transport draft (see moq-transport below).
just test interop --all --versions ietf

# Or pick the versions, `auto` being the default moq-lite run.
just test interop --versions auto,moq-transport-18,moq-transport-22

# Subscription termination: Rust/JS response bytes over in-memory transports.
just test bare-fin

# Negative control: no publisher, every subscriber must time out.
just test interop-negative

# Browser-to-browser media output and lifecycle, plus its own negative controls.
just test media
```

Subscriber names: `rust`, `python`, `go`, `kt`, `swift`, `cpp`, `js` (browser), `js-native-node`,
`js-native-bun`, `c`, `gst`. Publisher names: `rust`, `python`, `go`, `kt`, `swift`, `cpp`, `js`.

`--changed` reads the diff with [`scope.py`](scope.py), which selects the widest of:

| Changed | Runs |
| --- | --- |
| Anything `moq-ffi`, `libmoq`, or `moq-relay` builds on, other shared code, and any unclassified path | `--active` and the Rust/JS wire preflight, plus each frozen client or GStreamer the diff also touches |
| One client's own directories | that client, Rust, and any other client touched |
| Crates outside that closure, such as the gateways (`moq-hls`, `moq-rtmp`, ...) | Rust only |
| `README.md` or Markdown under `doc/` and `quest/` | nothing |

The crates come from `cargo metadata`, so a new dependency of a binding joins
`--active` by itself. Only Nightly and an explicit `--all` run every client.
Runs without `--changed` always run the preflight.

Local in-tree `--all` and `--active` build once and overlap the matrix and finish cases with
the raw-tail cases. Use `--parallel` to opt in with explicit axes or a client-only
`--changed BASE` run. The two shards use separate relay endpoints and logs, and
either shard failing fails the run. Each shard records into the same results file
when `HARNESS_RESULTS` is set.

A client whose source build fails fails only its own matrix cells (see
`mark_broken` in `interop.sh`); it never aborts the rest of the run.

## Released wire compatibility

`just test wire-compat` compares this checkout with the newest stable,
non-yanked crates.io and npm releases. The existing Interop workflow runs it
nightly and on demand on `main`. Registry installation is omitted from PR runs;
resolver and removed-version regressions run through `just test harness`.

The run records exact releases, npm's resolved lockfile, both CLI help outputs,
and each matrix cell in the harness artifacts. It uses checksummed GitHub
binaries when available on Linux x86\_64, with an exact-version `cargo install`
fallback. Run inside `nix develop`. `WIRE_COMPAT_BIN` names a directory that
`just test wire-compat-build DIR` filled with this checkout's binaries, to skip
building them.

Four sources sign JWTs: current and published Rust CLI, and current and
published `@moq/auth`. Both Rust CLIs and both JavaScript packages verify every
token and assert its normalized root and permission scope. Current and released
`hang` and `@moq/hang` encode and decode one another's catalogs and legacy frame
headers, checking the exact timestamp and payload. These are format checks,
independent of a media decoder.

The [drain harness](../drain/README.md) runs twice, from released to current
and back. A current JS viewer keeps one moq-lite-07 subscription across each
GOAWAY and checks for missing, repeated, or corrupt groups. The report names
the direction, candidate commit, and released relay version.

The media session lanes take the moq-lite drafts from each CLI's `--connect-version`
choices. IETF drafts are left out on purpose: our clients and relays always
prefer moq-lite with each other. `just test interop --versions ietf` covers
moq-transport within this checkout (see [moq-transport](#moq-transport)). The relay
offers only the cell's version, and JavaScript checks the negotiated version.
The relay is anonymous here, since released binaries may predate AUTH; the
default matrix covers tokens and grants.
Current Rust media publishers feed released Rust and JS readers, then released
publishers feed current readers, through both relay sources. Each reader is its
own lane, `media-rust` and `media-js-native-node`. Each Rust CLI publishes the
stereo interop tone from fragmented MP4 (released CLIs publish it as CMAF) as
Opus alone, since the released `@moq/hang`'s libav fallback has no AAC decoder, and
every reader must decode both a video frame and the tone, which `tone.py`
judges as in the matrix: a garbled decode, a missing audio rendition, or a
timestamp gap fails the lane, and the swapped-tone control must fail it. Rust
exports decode through ffmpeg, which also logs each decoded audio frame's
timestamp. The JS reader is `compat/client.ts`, not the interop subscriber,
whose API follows the checkout. One copy runs against each package set, using
only API both have: it reconstructs the catalog, decodes the container, and
decodes audio through the libav fallback: the released `@moq/hang/util`'s up to 0.5, and
`@moq/libav` loaded by the client itself from 0.22. It copies samples in the
decoder's own layout, since the released fallback garbles every channel past
the first when converting to planar. The FETCH lanes keep a video-only publisher.
Before cross-version sessions, current and released media controls each run
with their own relay, publisher, and Rust/JS readers on moq-lite-06. The staged
compat client observes the announcement with that control's own packages, so
the released control is independent of the checkout's discovery code. These
controls always run, including when a planned break skips cross-version lanes,
so a broken reader cannot make compatibility failures ambiguous.

The draft decides whether FETCH runs (lite-05 onward); an older draft is logged
and its FETCH lanes skipped, so a library that drops FETCH on a draft that has it
fails those lanes. Both Rust versions FETCH the group the
publisher's own compat client observed and compare every frame's exact
payload. JS publishers write one group after that subscriber's demand, and the
opposite-source Rust CLI FETCHes it by the same observed ID.

Every session cell runs, and the run counts the cells that ran and were
skipped, then lists each failing cell before it fails.
Checkout-only versions are logged and omitted. Removing a released version
fails before sessions start. A maintainer-approved break belongs in
`compat/planned-breaks.json` with its reason and the exact affected release
versions. Keyed by a protocol name it skips every cell of that version, and
excuses the checkout removing it; with `cells` it skips only the named lanes,
optionally narrowed to versions, a relay source, or a publisher source. Every
skipped cell is logged with the break's name. Entries become errors once an
affected release changes or no longer offers a listed version, forcing a
re-measure. Future WIP drafts receive no automatic exception.

`just test wire-compat --remeasure` is that re-measure. Release remeasure runs
it after Rust or JS publication changes a planned-break pin (see `RELEASE.md`).
It runs the cells planned breaks cover
without letting them fail the run, then rewrites `compat/planned-breaks.json`:
a break with a failing cell is re-pinned to the releases just measured, and one
with none is deleted. It prints each break's failing cells; the release workflow
copies that report into the pin-update PR body and retains the report, versions,
and every cell's logs and verdict inputs (not the staged binaries or media) for
seven days. Reasons describe why a break is allowed; the measured pins and PR body record its current extent.

## Media QA

The matrix asks "did bytes arrive and did a pixel light up". That passes on a
frozen picture, on silence, and on audio a second out of step, so
`just test media` measures the media itself, browser to browser.
Use `just test media --media-engines chromium,firefox,webkit` to run each pinned
Playwright player against a Chromium publisher, and `--media-publisher firefox` to
publish from Firefox instead. Chromium comes from the root devShell;
the dedicated Firefox CI job installs both engines. Both browser publishers use
the same content tolerances and five browser negative controls. The default
Chromium pass also runs the native publisher cases and their offset control.
A missing runtime or required API fails that engine by name.
Firefox and WebKit pages explicitly use WebSocket; Chromium keeps normal
transport selection. This does not measure Firefox's QUIC path.

The capability report names the engine version and separately lists missing
publisher and player APIs. Capabilities are measured on every run rather than assumed
from an engine name. A publisher needs one of the capture paths `@moq/publish` tries,
in order: a window `MediaStreamTrackProcessor` (Chromium), one in a worker the track
is transferred to (Safari), or a `<video>` element sampled per presented frame.
Firefox 157 in Playwright 1.64 has neither `MediaStreamTrackProcessor` nor a
transferable `MediaStreamTrack`, so a Firefox publisher takes the `<video>`
fallback. The fixture must log that fallback exactly when the probe predicts it,
or the run fails `capture path`. No Playwright engine on Linux takes the worker
path. Playwright WebKit is not Safari; Safari device/transport
bugs and real Firefox transport negotiation still require manual evidence.

Nightly runs Firefox in both roles against Chromium. Reproduce the publisher run
with `just test media --media-publisher firefox --media-engines chromium`.
Firefox captures the pattern with `canvas.captureStream()`. Both publishers use
`@moq/publish`'s default codec selection, which skips Firefox's AVC encoders (High
and Main reorder; Baseline buffers dozens of frames in realtime mode) for VP8, so
the rename case resizes that VP8 track first and then renames it onto VP9.
Chromium takes frames directly from the canvas to avoid leaking an in-flight
processor frame on teardown. Its camera case covers the window processor.

Firefox only resumes Web Audio on an output device, so each Linux run gets a
private null sink from `test/lib/pulse.py`. That sink renders in 50 ms blocks, so a fresh
player's context starts in tens of milliseconds, as on a real device; the null sink's
default 2 s block held a late joiner's audio, and with it live playback, for up to 2 s.
On Linux, Chromium uses its fake output because its audio graph barely advances
on the private sink. On macOS, Chromium uses its default output, so check the
selected device when investigating timing differences. Headless Playwright
mutes Chromium after the point where the harness measures volume.

Playwright's Linux WebKit 27.2 fails two
cases: its VP8 decoder keeps reporting the first coded size after an in-band
resize, failing coded-size growth, and detaching logs a WebSocket "Connection
reset by peer" console error that is not yet root-caused.

The publisher is a fixture, not a fake camera: a canvas painting a frame counter
as black/white blocks, and a tone stepping through a fixed frequency table. Both
are indexed off one `AudioContext` clock, so the subscriber can read the frame it
is presenting off the canvas, read the tone step off the player's own audio
graph, and compare them. **Everything measured is browser output.** Nothing here
observes a physical speaker or display; a run says the player emitted the right
samples, not that a machine played them.

Each run covers, against a real local relay:

- **capabilities** - probes native APIs separately for the publisher and player, and fails
  naming what is missing rather than skipping a case.
- **cold start** - the publisher reports when it is announced and encoding, then
  a fresh page joins. As in the matrix, playback must start on the first page load.
- **user gesture** - Chromium is launched with
  `--autoplay-policy=document-user-activation-required`, which applies to
  top-level Web Audio contexts. The fixture and player graphs must be suspended
  before either page is clicked, then both must carry audio afterwards. Firefox
  is launched with its Web Audio autoplay block enabled. Playwright's usual page
  reads grant activation and would invalidate this assertion, so the player logs
  each sample to the console and the harness never evaluates in a player page
  before its click. The Chromium fixture is read over CDP with
  `userGesture: false`, and capability probes run in a separate page.
- **capture permission** - only Chromium publishers run this case because
  Playwright cannot change Firefox camera and microphone grants in the same
  context. The camera case uses a fake device for deterministic
  input, while Playwright denies and then grants permissions. Both source errors
  must be visible; neither a full nor a microphone-only denial may announce a
  broadcast. Granting both permissions must recover and encode without reload.
  The fake device is not physical hardware, and the headless permission decision
  is not a person clicking a browser prompt.
- **pause and resume**, **unsubscribe and rejoin**, **detach and reattach**,
  **publisher stop and same-path republish**, and **late join**. The late
  joiner may first show the GOP from before the demand gap, but it must present
  a frame within 5s of loading and then play, with the presented frame moving,
  within 1.5s of the fixture's painted frame within 2s, both bounds about twice
  the worst seen in looped runs under CPU load. A rejoin and a reattach cross
  the same demand gap, so they must reach live the same way.
- **codec identity and coded-size changes** - switching codecs (onto VP8, or from
  VP8 onto VP9 when the publisher's default is already VP8, as on Firefox) keeps the
  broadcast and rendition ID while moving to a fresh track. Playback must keep
  advancing and in sync through the change. A VP8 resize, run before the
  switch when the default is VP8, doubles the presented dimensions on the same track. The pixels carry a source generation, so old
  pictures cannot reappear after the new generation starts presenting.
- **audio format changes** - the fixture moves its capture from 48 kHz to 24 kHz,
  then from mono to stereo. Each change re-mints the audio rendition's track; the
  player must follow onto it and stay there, with the window across the change
  held to the cold start's tone and sync agreement. A worklet on the player's output
  counts silent render quanta across the switch. The run prints the longest
  silence at the handoff and the longest after it, with how far into the
  measurement each started, and does not fail on either. Past 20 ms it also
  prints what stalled the pages.
- **audio rendition switch** - the fixture adds a second Opus rendition of the
  same tone, and the player is pinned to it and back by name. The same grading
  applies as for a format change.
- **mute and volume** - the probe's tone analyser hangs off the player's graph
  root, upstream of its private volume gain, so `src/instrument.ts` also taps
  everything connected to `AudioContext.destination`. At volume 1 and 0.25 the
  speakers must carry that fraction of the root's level, within 10% (both
  analysers read one context in one tick, so they differ by at most a render
  quantum); muted, they must be silent while the picture keeps playing.
- **AAC publish and codec change** - the fixture publishing AAC from its first
  frame, and switching its rendition from Opus to AAC. Chromium encodes AAC only
  through a platform encoder, which Linux builds lack, so this run reports a skip
  naming the missing encoder wherever the capability probe finds none.
- **viewer feedback** - the fixture's catalog solicits feedback at a path of its
  own, and the cold-start `<moq-watch>` publishes a `player.echo` broadcast there.
  The Rust CLI's `moq export echo` reads it back into `interop-echo`
  (`clients/rust/echo.rs`), which parses each snapshot as `hang::echo::Snapshot`
  and must see every rendition the player reads, under its catalog ID, with frames
  received and decoded advancing between two snapshots. A break in the snapshot
  shape, the rendition keys, or those counters on either the browser's or Rust's
  side fails here; other counters read as zero when missing and go unchecked.
- **native publisher** - the Rust CLI imports ffmpeg's rendering of the same
  pattern (`src/native.ts`: `drawbox` filters for the counter strip, an
  `aevalsrc` step table for the tone), so the player grades a native importer's
  timestamps for sync. One run sends an Opus and an AAC rendition and switches
  between them; another sends AAC alone, so AAC playback is graded on every host.
  `src/native.test.ts` renders the filters and requires the fixture's own
  decoder to read back every frame number and tone step.
- **resources return to baseline** - the page wraps `WebTransport`, `WebSocket`,
  `AudioContext`, and `Worker` to count live identities, so a detach that leaks a
  session is visible rather than merely invisible.

Tolerances come from the fixture: video must present at half the fixture's 30fps
or better and never go backwards, the tone must stand 15dB above the spectrum's
median, and audio/video skew must stay within one 200ms tone step for 90% of
samples. One step is the floor set by the analyser window straddling a step
boundary and the canvas holding a frame up to one frame old.

Each window opens once the player's audio buffer has filled and plays. Until
then the player holds its first decoded frame, silent, for its sync delay, which
rises past 400ms under load; that is startup, not a gap in playback.

Run a focused lifecycle case with `just test media --media-cases rename`.
It uses the same real fixture, player and content oracles while leaving cold-start
grading and the unrelated negative controls to the default full run. A focused
pass makes no claim about those omitted checks.

`just test media --media-cases replacement` keeps publisher A open while B takes
the same path, then closes B and follows A again. Lite-07, lite-06, and IETF draft
22 viewers must present each run's marked pixels and synchronized audio, with
no A pictures spliced into B. Identity-aware viewers also check the broadcast
identities. Both publishers use lite-07. Each switch must present within a bound
derived from its parts, counted from B's readiness (connected, with catalogs) or
B's withdrawal: the relay's 300 ms announcement hold, five loopback round trips
at QUIC's 1 ms timer granularity, the 500 ms GOP, one frame to decode, the 50 ms
playback delay, and the original observation allowance of one page sample plus
100 ms for the driver. Publisher preparation
is not part of it.

The fallback rejoins an incumbent that encodes its audio on demand, so it replays the
audio it captured while nobody listened, as far back as the returning subscription asks.
The player joins live, so a moq-lite viewer asks for its delay and the time its first groups
take to arrive. A relay serving a moq-transport SUBSCRIBE asks for a live join too, so neither
wire replays the retention ahead of the live edge.

The CLI integration suite's `identities` cases exercise the real QUIC relay with
lite-07, lite-06, and IETF draft 22. Held catalog snapshots and media
subscriptions keep A while fresh catalog handles resolve B with fresh sibling
pins. Later metadata and FETCH work cannot join B through A's retired handle;
withdrawing B reveals the still-live A to fresh readers. Announcement followers
must see each switch within the relay's and the reader's announcement holds plus
one round trip.

The run ends with negative controls. Each injects a defect and names the
assertion that has to catch it, and passes only by failing there:

| Control | Must fail |
|---|---|
| tone muted at the source | `audio tone` |
| picture frozen after the first frame | `video progress` |
| tone table shifted 800ms ahead of the picture | `audio/video sync` |
| the native publisher's audio delayed 800ms (`-itsoffset`) | `audio/video sync` |
| the detached player's session never torn down | `resource baseline` |
| the latecomer's player delayed 3s behind live | `late join reaches live` |

The leaked-session control waits for an extra `AudioContext` rather than an extra
session: every player on one relay URL shares a transport, so a session count
cannot move.

The worker capture path and physical playback remain outside this suite.

The relay's port is reserved for the run rather than fixed, so two checkouts can
run the interop test at once; `INTEROP_PORT` pins one instead. A failing run keeps its
directory, including a Playwright trace of the failing page, and CI uploads it;
`HARNESS_KEEP=1` keeps a passing run's too. See [the harness
contract](../README.md).

## Layout

```text
interop.sh              orchestrator: build clients, run the relay + matrix or media checks
interop.toml            relay config (token auth via `moq auth serve`, self-signed localhost)
report.py               the CI report: case records to a static pass/fail page
tone.py                 judges a subscriber's decoded audio against its publisher's tones
bare-fin.ts             the JS side of `just test bare-fin`, driven by moq-net's tests
varint.ts               the JS side of the varint check, driven by moq-net's tests
clients/
  rust/ready.rs           exact broadcast announcement observer (`interop-ready`)
  rust/audio.rs           the Rust subscriber's audio decode via rs/moq-audio (`interop-audio`)
  rust/tail.rs            the finite raw-track client (`interop-tail`)
  rust/catalog.rs         the compressed-catalog publisher (`interop-catalog`)
  rust/hls.rs             the HLS grid publisher and reader (`interop-hls`)
  python/interop.py       publish/subscribe via py/moq-rs (import moq)
  go/main.go              publish/subscribe via go/wrapper (import moq-go/moq)
  kt/src/main/kotlin/     publish/subscribe via kt/moq (import dev.moq)
  swift/main.swift        publish/subscribe via swift/Sources/Moq (import Moq)
  cpp/main.cpp            publish/subscribe via cpp/moq (find_package(moq-cpp))
  js/                     headless-Chromium publish/subscribe via @moq/watch + @moq/publish
    driver.ts             the interop matrix's browser publisher/subscriber
    close.ts              the refused session's close code and reason
    media.ts              the media output + lifecycle checks
    harness.ts            shared Playwright plumbing
    src/contract.ts       what the page and its drivers agree on, free of browser imports
    src/fixture.ts        the deterministic publisher (frame counter + stepped tone)
    src/pattern.ts        how that fixture encodes itself into the picture and the audio
    src/native.ts         the same pattern as ffmpeg filters, for the native publisher
    src/probe.ts          subscriber-side measurement, taken at the sinks
    src/instrument.ts     live counts of the platform resources the page holds, and the speaker tap
    src/holds.ts          where each page's audio stood still: capture, encoder, arrival, decoder
    src/stalls.ts         each page's main-thread stalls
    src/close.ts          the refused session, read off `WebTransport.closed`
  js-native/subscribe.ts  subscribe via @moq/net + @moq/hang + the WebTransport polyfill
  js-native/catalog.ts    the compressed-catalog reader, pinned to one version
  js-native/hls.ts        the HLS grid publisher via @moq/hang
  c/subscribe.c           subscribe via rs/libmoq
```

## CI

`.github/workflows/interop.yml` runs the full matrix nightly (and on demand), then
Rust and the browser again on the newest moq-transport draft. Sunday's run and a manual
one replace that second pass with the full matrix on every even draft (`--all --versions ietf`). A red cell means a real interop break in the current tree.

The released wire compatibility check installs packages no lock file pins, so it has its
own job, with a read-only token and no shared build cache. It runs only on `main`, on the
binaries the matrix job built, or builds them itself when that job uploaded none.

The scheduled run on `main` publishes its report to <https://git.moq.dev/interop/>;
every other run keeps it as the `interop-report` artifact. The report is a pass/fail
table of publisher by subscriber for each suite, case, transport, and version, plus each
workflow step's outcome, from both jobs. A red cell links to its run and its job's failure artifact, and
its tooltip names the log inside that artifact.

The report reads records, never logs. With `HARNESS_RESULTS` set, `interop.sh` and
`compat.sh` append one JSON line per case through `harness_result` (`test/lib/harness.sh`):
suite, case, publisher, subscriber, transport, version, outcome, seconds, detail, and
log. A run first records every case it will reach as `not run`, before building
anything, so a harness that dies in setup or mid-suite leaves red `not run` cells
rather than missing ones. Transport and version are `auto` where each client negotiates
its own; a pinned pass, the drop lanes, and wire-compat record their version. `report.py` renders the page:

```bash
HARNESS_RESULTS=/tmp/results.jsonl just test interop
just test interop-report /tmp/interop-report --results /tmp/results.jsonl ""
```

## Subscription termination

`just test bare-fin` exchanges encoded subscription responses between Rust and
JS, then feeds them into each implementation's subscriber over an in-memory
transport. It checks bare FIN before and after SUBSCRIBE\_START on lite-05/06/07,
and FIN without PUBLISH\_DONE on IETF draft-18. Clean-end controls use the same
path. On lite-05/06/07 it also ends a track owing group 0 and kills the session
before that group arrives, which each subscriber must end with the session's error. This tests response interoperability, not network delivery or relay behavior.
The interop workflow runs it alongside the real-transport matrix.

## Varints

Every `just test interop` run starts with `varint_interop` in moq-net, which
hands moq-net's QUIC and leading-ones encodings of each varint size boundary
(plus 2^53, where a JS `number` stops being exact, and 2^62 - 1) to
`varint.ts`. That script decodes them into js/net's `U64`, checks its
`number` conversion, and returns js/net's own encodings, which Rust requires to
match byte for byte and decode back to the same value.

`lite_auth_unsupported_interop` sends an AUTH\_OK followed by AUTH\_ERROR
NOT\_SUPPORTED across Rust and JS in both directions, checking that the later
refusal retains its meaning and both bindings emit the same bytes.

`lite_tracks_interop` checks moq-lite-07's Tracks Stream both ways: `tracks.ts`
answers a Rust TRACKS request with js/net's publisher, whose listing (each
TRACKS\_ADD with its kind and info, a datagram track's DATAGRAMS\_INFO beside a
track's TRACK\_INFO of the same name, SYNCED, a TRACKS\_REMOVE and a datagram
track's TRACKS\_FINISH, then the FIN when the broadcast ends) Rust decodes, and it
re-encodes Rust's listing events of both kinds byte for byte.

`lite_varint_interop` runs next to it and does the same through moq-lite's
version dispatch: `lite-varint.ts` decodes Rust's lite-06 (QUIC) and lite-07
(leading-ones) varints, a SETUP carrying a 62-bit Hop ID, a datagram, and a
GROUP stream with frames, and re-encodes them byte for byte. Past 2^62-1 the
range is per version: JS writes lite-07's 64-bit values, which Rust reads back,
and JS refuses them on lite-06.

`ietf_datagram_interop` does the same for moq-transport's `OBJECT_DATAGRAM` on
each supported draft: `ietf-datagram.ts` decodes Rust's datagrams and their
Timestamps and re-encodes them byte for byte, and Rust decodes the datagram the
JS publisher sends.

`ietf_track_status_interop` sends Rust's `TRACK_STATUS` to the JS publisher on
each supported draft through `track-status.ts`, and Rust decodes each
`TRACK_STATUS_OK` and the refusal for a missing broadcast the way its
subscriber reads them.

The finite-tail matrix also publishes compressed tracks from Rust and native JS through
the relay, in both directions on lite-07 and lite-06. It checks multiple frames in each
DEFLATE window, empty frames, the plain fallback and the received track's codec flag.

The same finite track also crosses the relay on lite-07 as a metadata subscription
(`broadcast.meta`), Rust to Rust and in both directions with each native JS runtime:
the reader checks every group arrives, with each frame's declared size and no
payload read, and the declared end.

The compressed-catalog lane then fans one Rust hang catalog out to three native JS
readers at once, each pinned to lite-07, lite-06, or moq-transport-22 and reading it as
`@moq/watch` does. Only the lite-07 reader sees the flag; the other two share the relay's
inflated copy, so `moq_relay_inflated_bytes_total` must grow by exactly the catalog's
inflated size. The harness enables the relay's `[internal]` listener for aggregate counters.

The HLS grid lane has the Rust publisher (moq-mux) and each native JS runtime
(`@moq/hang`) publish one fixed frame schedule, with GOPs on and off the 2 s grid, a
discontinuity, and a finish, and the Rust reader prints each broadcast's declared
`sync.interval` and every rendition's groups with their first pts, the input an HLS
edge numbers segments from. The two readouts must be identical, so a browser-published
broadcast exports as HLS like a native one.
