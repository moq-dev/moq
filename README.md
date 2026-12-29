<p align="center">
	<img height="128px" src="https://github.com/moq-dev/moq/blob/main/.github/logo.svg" alt="Media over QUIC">
</p>

[![crates.io](https://img.shields.io/crates/v/moq-net?label=crates.io)](https://crates.io/crates/moq-net)
[![docs.rs](https://img.shields.io/docsrs/moq-net?label=docs.rs)](https://docs.rs/moq-net)
[![npm](https://img.shields.io/npm/v/@moq/net?label=npm)](https://www.npmjs.com/package/@moq/net)
[![PyPI](https://img.shields.io/pypi/v/moq-rs?label=PyPI)](https://pypi.org/project/moq-rs/)
[![Docker](https://img.shields.io/docker/v/moqdev/moq-relay?sort=semver&label=Docker)](https://hub.docker.com/r/moqdev/moq-relay)
[![Benchmarks](https://img.shields.io/badge/benchmarks-weekly-blue)](https://git.moq.dev/bench/)
[![Discord](https://img.shields.io/discord/1124083992740761730?label=Discord)](https://discord.moq.dev)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue)](#license)

# Media over QUIC

[Media over QUIC](https://moq.dev) (MoQ) is an open-source live media and real-time data stack built on QUIC and WebTransport. One protocol covers calls, broadcasts, ingest, and live data, with **sub-second latency** through **relays that cache and fan out**.

## Try It in 10 Seconds

Save this as `index.html` and open it. There is nothing to install or build:

```html
<script type="module" src="https://esm.sh/@moq/watch/element"></script>

<moq-watch url="https://cdn.moq.dev/demo" name="bbb.hang" muted>
    <canvas></canvas>
</moq-watch>
```

That is Big Buck Bunny, live from a public relay. Remove `muted` for sound, which starts once you click the page.

### Try It Live

The hosted demos at **[moq.dev/demo](https://moq.dev/demo)** run on MoQ (the app demos live in [`moq-dev/demos`](https://github.com/moq-dev/demos)):

- **[Watch](https://moq.dev/watch?project=demo&name=bbb.hang)** & **[Publish](https://moq.dev/publish)**: browser playback (`<moq-watch>`) and webcam publishing (`<moq-publish>`).
- **[hang.live](https://hang.live)**: multi-party video conferencing with spatial audio and chat, built without WebRTC.
- **[MoQ Boy](https://moq.dev/boy)** ([source](https://github.com/moq-dev/demos/tree/main/boy)): crowd-controlled Game Boy (video down, button inputs up, sleeps when nobody is watching).
- **[CARLA Teleoperation](https://moq.dev/carla)** ([source](https://github.com/moq-dev/demos/tree/main/carla)): steer simulated trucks in real time with on-demand cameras, vehicle controls, and telemetry on one connection.

Want a real-world story? See how [autonomous boats run MoQ over cellular and Starlink](https://moq.dev/robotics), or read the [blog](https://moq.dev/blog) ([Replacing WebRTC](https://moq.dev/blog/replacing-webrtc), [Replacing HLS/DASH](https://moq.dev/blog/replacing-hls-dash), [On a Boat](https://moq.dev/blog/on-a-boat)).

## Quick Start

Install the `moq` CLI on macOS (Apple Silicon) or Linux (x86\_64, aarch64, armv7; glibc 2.34+), then play the same stream right in your terminal (`q` quits). These commands need a `moq` newer than 0.22.12:

```sh
curl -fsSL https://moq.sh | sh
moq --connect https://cdn.moq.dev/demo --broadcast bbb.hang play --render terminal
```

Publish a test pattern to the public relay, where anyone can find it, and open the printed link:

```sh
NAME="test-$RANDOM.hang"; echo "https://moq.watch/anon/$NAME"
moq --connect https://cdn.moq.dev/anon --broadcast "$NAME" import testsrc
```

For sound and full quality, pipe a broadcast into [FFmpeg](https://ffmpeg.org/download.html) with `moq ... export fmp4 --max-delay 500ms | ffplay -`.

Or run your own relay with Docker, then publish and play with `--connect http://127.0.0.1:4443`:

```sh
docker run --rm -p 127.0.0.1:4443:4443/udp -p 127.0.0.1:4443:4443/tcp moqdev/moq-relay \
    --listen '[::]:4443' --listen-tls-generate localhost --web-http-listen '[::]:4443' --auth-public ''
```

Homebrew, apt, dnf, winget, Cargo, and Nix packages are in the [install guide](https://doc.moq.dev/setup/install). Full documentation lives at **[doc.moq.dev](https://doc.moq.dev)**.

## Why MoQ?

- **Skips instead of buffering**: every group of frames rides its own QUIC stream. Under congestion, stale video is dropped while audio and fresh frames go first.
- **Relays, not SFUs**: a relay merges matching subscriptions, caches recent media, and never parses it. No SDP, ICE, or TURN; just dial a URL.
- **Pull, not push**: nothing leaves a publisher until someone subscribes. Have 1,000 cameras? Only upload the ones anyone is watching.
- **Per-viewer latency**: 100 ms for a remote operator, 10 s for bad Wi-Fi, and a full archive, all from the same broadcast and relay.
- **Media plus any live data**: video, audio, chat, transcripts, game inputs, and telemetry share one connection with explicit priorities.

It isn't the right tool for everything:

| | MoQ (this repo) | WebRTC / LiveKit | LL-HLS / DASH | RTMP / SRT | WebSockets |
| --- | --- | --- | --- | --- | --- |
| **Latency** | Each viewer picks: real-time to many seconds | Sub-second; the browser owns the jitter buffer | Usually a few seconds | RTMP grows with TCP loss; SRT uses a fixed buffer | Low until a lost packet stalls the socket |
| **Fan-out** | Relays merge subscriptions, cache, and cluster; the CDN market is young | An SFU forwards to each viewer; large audiences need cascading | Any HTTP CDN; the most proven at scale | Point-to-point; repackage for viewers | Build your own |
| **Congestion** | Skips old groups, sends audio and new video first | Lowers quality and drops frames | Buffers, or switches rendition | RTMP stalls; SRT drops late packets | Everything waits in one TCP queue |
| **Infra & NAT** | UDP + TCP 443 straight to the relay. No TURN, but [no L7 HTTP reverse proxy](doc/setup/hosting.md) in front of `moq-relay` either | ICE and STUN, plus TURN on strict networks | Plain HTTPS through any proxy | Dedicated ports | HTTP proxies that allow upgrades |
| **Browsers** | WebTransport in Chrome, Edge, and Firefox 153+. Safari and iOS 17.4+ [fall back to WebSocket](https://doc.moq.dev/lib/js/#browser-support) (TCP) with WebCodecs, or use `moq export hls` for older devices | Built into every major browser, Safari included | Native on Apple, `hls.js` elsewhere | None | Transport only; bring a player |
| **Commercial DRM** | No player support | None | FairPlay, Widevine, PlayReady | None | None |
| **Bridge to MoQ** | n/a | [WHIP in, WHEP out](https://doc.moq.dev/bin/webrtc) | [HLS in and out](https://doc.moq.dev/bin/hls) | [RTMP](https://doc.moq.dev/bin/rtmp) and [SRT](https://doc.moq.dev/bin/srt), both ways | [`@moq/json`](js/json) for state and events |

Need DRM or existing TV apps today? Use HLS. Need a 1:1 call and nothing more? WebRTC is already in the browser. The gateways let you move one piece at a time; see the [full comparison](https://doc.moq.dev/concept/use-case/compare).

> **Standards & CDNs:** This repo implements [moq-lite](https://doc.moq.dev/concept/moq-lite) and [hang](https://doc.moq.dev/concept/hang) with compatibility for the IETF [moq-transport](https://doc.moq.dev/concept/standard) drafts. Self-host [`moq-relay`](rs/moq-relay) anywhere, use a managed CDN like [moq.pro](https://moq.pro) or [Cloudflare](https://moq.dev/blog/first-cdn), or mix both on the same broadcast.

## Measured Performance

Each number holds only for the conditions beside it. Rerun them from a [dev shell](#contributing):

| What | Result | Conditions | Reproduce |
| --- | --- | --- | --- |
| **Queueing delay under bufferbloat** | p95 **43 ms** with KBR, our default congestion control, against 636 ms with CUBIC (98% and 100% utilization) | [Simulated](bench/cc-sim/README.md) 30 s bulk upload over 4 Mbit/s, 40 ms RTT, and a 16x BDP drop-tail queue; mean of 3 seeds | `just bench-cc` |
| **Relay fan-out on one core** | **19,893 frames/s** to 2,000 viewers, 0 groups lost, 45.9 µs CPU per frame, 534 MiB peak RSS | 2026-12-16, aarch64 Linux, relay pinned to one CPU and the load generator unpinned, median of 10 runs. 300 B chat messages at 10 Hz, not video. p99 latency was 1.8 s with the 2 s join burst included | [Pinned recipe and commits](.github/release-perf.md#dedicated-quic-io-2026-12-16). `just bench-relay origin/release quic` runs the same workload unpinned, so its numbers differ |
| **Browser frame delay** | p50 **54.4 ms**, p95 61.3 ms from canvas paint to presentation | [2026-12-27 run](https://doc.moq.dev/benchmarks#browser-playback) at [`f3f0c142c6`](https://github.com/moq-dev/moq/commit/f3f0c142c6): 10 s pass (301 matched frames) of 720p30 H.264 at 2.5 Mbit/s, headless Chromium with software codecs, local relay, so no network delay | [`just bench-browser --scenarios media`](bench/browser/README.md) |
| **Player download** | **339 kB** gzip, 288 kB Brotli for `<moq-watch>` | [First-load JS](sh/size/bundles.ts) at [`886248be7d`](https://github.com/moq-dev/moq/commit/886248be7d) (2026-12-26), minified. Codec fallbacks load only when needed | `just js build && bun sh/size/bundles.ts .tmp/size` |

When that simulator's link instead steps from 4 to 1 Mbit/s once, over a 4x BDP queue, KBR drains the backlog in 1.81 s and CUBIC never does before the link recovers 10 s later. Don't read that as a bound: deeper drops, or ones that land elsewhere in the probe cycle, have taken up to 11 s to detect ([#13929](https://github.com/moq-dev/moq/issues/13929)).

See the [latency and relay benchmarks](https://doc.moq.dev/benchmarks) for setup details and the [weekly scorecard](https://git.moq.dev/bench/) for Rust, TypeScript, video quality, and size trends.

## Code in 30 Seconds

**HTML**: publish your camera and watch it back. Pick your own name, since `/anon` is public:

```html
<script type="module">
    import "https://esm.sh/@moq/publish/element";
    import "https://esm.sh/@moq/watch/element";
</script>

<moq-publish url="https://cdn.moq.dev/anon" name="my-room/camera.hang" source="camera">
    <video muted autoplay></video>
</moq-publish>

<moq-watch url="https://cdn.moq.dev/anon" name="my-room/camera.hang" muted>
    <canvas></canvas>
</moq-watch>
```

**Rust**: publish any live data with [`moq-net`](rs/moq-net) and [`moq-tokio`](rs/moq-tokio).

```sh
cargo add moq-net
cargo add tokio --features macros,rt-multi-thread
cargo add moq-tokio anyhow url
```

```rust
use anyhow::Context;
use moq_net::{Timestamp, frame::Frame, origin::RouteOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Create a broadcast with one track, then announce it. Dropping `route` takes it offline.
    let origin = moq_tokio::origin::spawn();
    let route = origin.route("my-room/alice", RouteOptions::hidden())?;
    let chat = route.broadcast().create_track("chat", None).context("track already exists")?;
    route.announce()?;

    // Serve it through a relay, reconnecting as needed.
    let client = moq_tokio::connect::Config::default().init(Default::default())?;
    let url = url::Url::parse("https://cdn.moq.dev/anon")?;
    let session = client.with_publisher(&origin).connect(url).await?;

    // Each group stands alone, so a late subscriber starts at the newest one.
    let group = chat.append_group(Frame::new(Timestamp::unscaled(0), "hello from Rust"))?;
    group.finish_at(1)?;

    session.closed().await?;
    Ok(())
}
```

**TypeScript**: while that runs, read it from a browser, Node, Bun, or Deno with [`@moq/net`](js/net).

```ts
import * as Moq from "@moq/net";

const origin = new Moq.Origin.Producer();
await Moq.Connection.connect({ url: new URL("https://cdn.moq.dev/anon"), consume: origin });

const broadcast = await origin.request(Moq.Path.from("my-room/alice")).broadcast();
const track = broadcast.track("chat").subscribe();
for (let group = await track.recvGroup(); group; group = await track.recvGroup()) {
    const frame = await group.readFrame();
    if (frame) console.log(new TextDecoder().decode(frame.payload));
}
```

Next: [examples](https://doc.moq.dev/setup/examples), [`@moq/room`](js/room) for multi-party calls, or the [library guide](https://doc.moq.dev/lib/) for Python, Swift, Kotlin, Go, C, and C++.

## What You Can Build

[Compare MoQ, WebRTC, and LL-HLS](https://doc.moq.dev/concept/use-case/compare) or pick a use case below.
See the [migration guides](https://doc.moq.dev/migrate/) for an incremental
move from LiveKit, HLS, WebSockets, or RTMP/SRT/RTSP.

| Use case | Replaces | Tools & libraries in this repo | Docs |
| --- | --- | --- | --- |
| **Conferencing & rooms** | WebRTC, SFUs | [`@moq/room`](js/room), [`@moq/publish`](js/publish), [`@moq/watch`](js/watch), [`moq-webrtc`](rs/moq-webrtc), [`moq-relay`](rs/moq-relay) | [vs WebRTC](https://doc.moq.dev/concept/use-case/conferencing) |
| **Voice & video AI** | WebRTC, WebSockets | [Python `moq-rs`](py/moq-rs), [`@moq/watch`](js/watch), [`@moq/publish`](js/publish), [`@moq/json`](js/json) | [MoQ for AI](https://doc.moq.dev/concept/use-case/ai) |
| **Live streaming & distribution** | HLS, DASH | [`moq-relay`](rs/moq-relay), [`@moq/watch`](js/watch), [`moq-hls`](rs/moq-hls), [`moq-transcode`](rs/moq-transcode), [`moq-archive`](rs/moq-archive) | [vs HLS/DASH](https://doc.moq.dev/concept/use-case/distribution) |
| **Contribution & ingest** | RTMP, SRT, RTSP, WHIP | [OBS (`moq-dev/obs`)](https://github.com/moq-dev/obs), [GStreamer](rs/moq-gst), [`moq-cli`](rs/moq-cli), [`moq-rtmp`](rs/moq-rtmp), [`moq-srt`](rs/moq-srt), [`moq-rtsp`](rs/moq-rtsp) | [vs RTMP/SRT](https://doc.moq.dev/concept/use-case/contribution) |
| **Robotics & teleoperation** | WebRTC, raw RTP | [`moq-net`](rs/moq-net), [`moq-video`](rs/moq-video), [`moq-audio`](rs/moq-audio), [`moq-json`](rs/moq-json), [C++](cpp/moq), [Python](py/moq-rs) | [Concepts](https://doc.moq.dev/concept/) |
| **Interactive & real-time data** | WebSockets, DataChannels | [`moq-net`](rs/moq-net), [`@moq/net`](js/net), [`moq-json`](rs/moq-json), [`@moq/json`](js/json) | [moq-lite](https://doc.moq.dev/concept/moq-lite) |

## What's in This Repository

### Applications, Plugins & Gateways

Ready-to-run binaries and plugins ([docs](https://doc.moq.dev/bin/)):

- **[`moq-relay`](rs/moq-relay)** ([docs](https://doc.moq.dev/bin/relay/)): scalable relay server with RAM caching, JWT auth, multi-region clustering, HTTP/metrics, and zero-downtime upgrades.
- **[`moq-cli`](rs/moq-cli)** (`moq`, [docs](https://doc.moq.dev/bin/cli)): all-in-one CLI media router to pipe FFmpeg, capture cameras and screens natively, play in a terminal or window, transcode ABR ladders on demand, record to S3/MP4, and [inspect relays](https://doc.moq.dev/bin/inspect). Capture, windowed playback, and transcoding are off by default: build with the `capture`, `play`, and `transcode` Cargo features (see [`rs/moq-cli/Cargo.toml`](rs/moq-cli/Cargo.toml)).
- **Plugins & studio**: [OBS Studio plugin & ingest router](https://github.com/moq-dev/obs) ([docs](https://doc.moq.dev/bin/obs)), [GStreamer plugin](rs/moq-gst) ([docs](https://doc.moq.dev/bin/gstreamer)), and [moq-studio](https://github.com/moq-dev/studio) (native GPU streaming studio).
- **Drop-in gateways**: bridge legacy stacks via `moq import` / `moq export` or embed the Rust crates directly: [WebRTC (WHIP/WHEP)](rs/moq-webrtc) ([docs](https://doc.moq.dev/bin/webrtc)), [HLS](rs/moq-hls) ([docs](https://doc.moq.dev/bin/hls)), [RTMP/E-RTMP](rs/moq-rtmp) ([docs](https://doc.moq.dev/bin/rtmp)), [SRT](rs/moq-srt) ([docs](https://doc.moq.dev/bin/srt)), [RTSP](rs/moq-rtsp), and [MPEG-TS](rs/moq-mux) ([docs](https://doc.moq.dev/bin/ts)).

### Libraries & Bindings

Two primary implementations (Rust and TypeScript) plus 6 native bindings, all speaking the same wire protocol ([library guide](https://doc.moq.dev/lib/)):

| Layer | Rust ([`rs/`](rs), [docs](https://doc.moq.dev/lib/rs/)) | TypeScript ([`js/`](js), [docs](https://doc.moq.dev/lib/js/)) |
| --- | --- | --- |
| Live pub/sub | [`moq-net`](rs/moq-net), [`moq-tokio`](rs/moq-tokio) | [`@moq/net`](js/net) |
| Media catalog & containers | [`hang`](rs/hang), [`moq-mux`](rs/moq-mux) | [`@moq/hang`](js/hang) |
| Capture, codecs & playback | [`moq-video`](rs/moq-video), [`moq-audio`](rs/moq-audio), [`moq-transcode`](rs/moq-transcode), [`moq-watch`](rs/moq-watch) | [`@moq/publish`](js/publish), [`@moq/watch`](js/watch) |
| Rooms, JSON state & archives | [`moq-json`](rs/moq-json), [`moq-archive`](rs/moq-archive) | [`@moq/room`](js/room), [`@moq/json`](js/json) |
| Authorization | [`moq-auth`](rs/moq-auth) | [`@moq/auth`](js/auth) |

**Native language bindings** (wrapping [`rs/moq-ffi`](rs/moq-ffi) via UniFFI, plus a plain C ABI; see [Layers](https://doc.moq.dev/lib/layers)):
[Python](py/moq-rs) ([docs](https://doc.moq.dev/lib/py/)) ·
[C++](cpp/moq) ([docs](https://doc.moq.dev/lib/cpp/)) ·
[C (`moq-c` / `libmoq`)](c/moq) ([docs](https://doc.moq.dev/lib/c/)) ·
maintenance-only: [Swift](swift) ([docs](https://doc.moq.dev/lib/swift/)) ·
[Kotlin](kt) ([docs](https://doc.moq.dev/lib/kt/)) ·
[Go](go) ([docs](https://doc.moq.dev/lib/go/))

## Architecture

MoQ is a small stack of independent layers.

**Rule 1**: the relay MUST NOT know anything about your application, media codecs, or even the available tracks. Everything can be end-to-end encrypted and the CDN will not care. **No business logic in the relay.**

Instead, [`moq-relay`](rs/moq-relay) routes generic live pub/sub ([`moq-lite`](https://doc.moq.dev/concept/moq-lite)) made of broadcasts, tracks, groups, and frames. Media logic lives above it in [`hang`](https://doc.moq.dev/concept/hang), which only clients and media servers understand. Extend it or replace it entirely with your own tracks.

Think of `hang` like HLS/DASH, and `moq-lite` like HTTP.

```text
┌─────────────────┐
│   Application   │   Your business logic
│                 │    - rooms, auth, AI, telemetry, game inputs
├─────────────────┤
│      hang       │   Media catalog & frame containers
│                 │    - codecs, timestamps, captions, JSON tracks
├─────────────────┤
│    moq-lite     │   Generic live pub/sub transport
│                 │    - broadcasts, tracks, groups, frames, datagrams
├─────────────────┤
│  WebTransport   │   Browser-compatible QUIC (with WebSocket fallback)
│      QUIC       │    - streams, prioritization, partial reliability
└─────────────────┘
```

Read [Concepts](https://doc.moq.dev/concept/) for the full walkthrough, or browse the [Internet-Drafts](https://doc.moq.dev/draft/) ([`drafts/`](drafts)) for wire specifications.

## For LLMs & Coding Agents

Building an app with MoQ using Claude Code, Cursor, Codex, or another coding agent? Paste this prompt to install the [MoQ skill](skills/moq/SKILL.md):

```text
Follow the instructions at https://doc.moq.dev/setup/agent/prompt.md
```

Or install it from your terminal:

```sh
npx -y skills add https://doc.moq.dev --yes
```

**Direct links for agents & automated retrieval**:

| Resource | Link | What it is |
| --- | --- | --- |
| Docs index (Markdown) | [doc.moq.dev/llms.txt](https://doc.moq.dev/llms.txt) | Concise index of every documentation page |
| Rust bundle | [doc.moq.dev/llms-rs.txt](https://doc.moq.dev/llms-rs.txt) | Core concepts, guides, and every Rust library page |
| TypeScript bundle | [doc.moq.dev/llms-js.txt](https://doc.moq.dev/llms-js.txt) | Core concepts, guides, every TypeScript library page, and public signatures |
| Operations bundle | [doc.moq.dev/llms-ops.txt](https://doc.moq.dev/llms-ops.txt) | Installing, hosting, and running the relay, CLI, and gateways |
| Drafts bundle | [doc.moq.dev/llms-drafts.txt](https://doc.moq.dev/llms-drafts.txt) | The wire specifications in one file |
| Full docs bundle | [doc.moq.dev/llms-full.txt](https://doc.moq.dev/llms-full.txt) | All guides, concepts, app, and library pages in one file |
| Single doc page as Markdown | `https://doc.moq.dev/<path>.md` | Append `.md` to any doc URL (e.g. `https://doc.moq.dev/lib/js/watch.md`) |
| Agent setup guide | [doc.moq.dev/setup/agent](https://doc.moq.dev/setup/agent) | App-building skill and repo workflow details |
| Repository instructions | [AGENTS.md](AGENTS.md) | Root rules and cross-package sync requirements (check nested `AGENTS.md` files too) |
| Repository map | [doc/setup/repository.md](doc/setup/repository.md) | Maps every feature to its crates, packages, tests, and docs |
| Runnable examples | [doc/setup/examples.md](doc/setup/examples.md), [`demo/`](demo) | Working code to inspect instead of guessing APIs |
| Wire specifications | [`drafts/`](drafts) | Editable Internet-Draft sources for `moq-lite`, `hang`, and extensions |

## Stability

`release` is the stable branch that gets published; `main` is the development trunk. `version.json`'s phase rejects published API breaks during `additive` and permits them during `breaking`. Every package follows [semver](https://semver.org) (a breaking API change bumps the first nonzero version number, e.g. `1.2.0` to `2.0.0` or `0.3.1` to `0.4.0`), and breaking wire changes are rare. See [Upgrade](https://doc.moq.dev/setup/upgrade) for migration guides.

## Contributing

**LLM-generated PRs only please.** If any code seems too organic, we'll invoke Claude to strip it of any personality. Bonus points if you explain your (human) use-case for any issues.

To get started, [set up Quest](https://github.com/kixel-ai/quest/blob/main/SETUP.md), open your coding agent in a checkout, and run a skill (in Codex, type `$` instead of `/`):

- `/quest-start <quest>` implements one planned task from [`quest/`](quest/) and opens its PR.
- `/quest-run` keeps going, starting ready quests and advancing your open PRs.

Fixing a bug without a quest? Open a PR directly.
For a new feature or a change to the public API or wire format that isn't tracked in `quest/`, [open an issue](https://github.com/moq-dev/moq/issues/new) first.
See the [contribution guide](CONTRIBUTING.md#ai) for details.

Run the full local demo (relay, test stream, and web UI) from a checkout with [Nix](https://nixos.org/download.html) and [flakes](https://wiki.nixos.org/wiki/Flakes):

```sh
nix develop -c just
```

It opens the watch, publish, and stats pages in your browser (or visit <http://localhost:5173/watch.html>). No Nix? See the [quick start guide](https://doc.moq.dev/setup/).

Run other commands inside `nix develop` so tool versions match CI:

```sh
just --list      # see all available commands
just             # start the local relay, demo media, and web server
just check       # lint, compile, and test what your branch changed
just fix         # auto-fix formatting and lints (same scope)
just ci          # run the merge queue's gate locally before pushing
```

See the [development guide](doc/setup/dev.md), [troubleshooting](https://doc.moq.dev/setup/troubleshooting), and [justfile](justfile) for full-repo checks (`--all`, `just gate`), cross-language interop tests, and Windows setup.

## Sponsors

MoQ is sponsored by [Variadic](https://variadic.sh), makers of [Pullfrog](https://pullfrog.com).

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or https://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or https://opensource.org/licenses/MIT)
