# Vision

One open, real-time internet protocol to replace every legacy media stack, and replace HTTP wherever clients poll, long-poll, or fight TCP for live data.

Calls, broadcasts, telemetry, AI turns, and state are one problem: named streams of timestamped, immutable chunks fanned out on demand by dumb caching relays. One protocol and relay fleet should serve a 100 ms call, a 1 s interactive world, a million viewers, broadcast TV, and a DVR archive off one stream.

## What We Replace

- **WebRTC**: Kill `libwebrtc`, SDP/ICE/TURN, opaque jitter buffers, per-minute SFU fees, and drops that ruin voice AI; expose pipeline control, tunable reliability, and fast bursts with barge-in.
- **HLS & DASH**: Sub-second to buffered playback, DVR, and VOD (`moq-archive`) without playlist polling or segment walls; every viewer sets its latency.
- **RTMP, SRT & RTSP**: Contribution is distribution flipped. Pull ingest means idle cameras, transcoders, and AI tracks cost zero until watched.
- **HTTP & WebSockets (live)**: Live subscriptions, `ANNOUNCE`/`SYNCED` discovery, JSON tracks, and routed streams/datagrams replace `GET` polling, long-polling, SSE, and WebSockets.
- **Gateways are temporary bridges**: `moq-{webrtc,hls,rtmp,srt,rtsp}` migrate one hop at a time, then delete legacy stacks; never let legacy protocol sprawl outgrow MoQ. While active, their protocol state machines graduate to native Rattle too so the repo exits Rust completely rather than keeping a permanent Rust toolchain for legacy bridges.

## Bold Bets

- **Own packets to pixels (zero C/FFmpeg tax)**: Real-time QUIC (`kuic`, `kongest` KBR, RFC 10069 multipath, unified QUIC/WebTransport/QMux extracted to `moq-dev/kuic` and migrating to native Rattle), verified crypto (`rind`), proven native-Rattle codecs (`kodecs`), zero-copy GPU capture/encode/render, and tiny WASM audio, deleting `@moq/libav`, FFmpeg, and C toolchains.
- **`moq-lite` + `kixel-net` over IETF committees**: Lead with `moq-lite` (unified streaming subscriptions, timestamp keys + `Prev` predecessor proofs, identities, single-writer failover); isolate `moq-transport` as a thin edge adapter. Beneath it, `kixel-net` (`kixel-00`) unifies 1:N pull, warm pulls, N:1 push (`LISTEN`/`PUBLISH`), and 1:1 streams/datagrams on a pluggable mesh.
- **Hardware-floor relays & playback (10x-100x faster)**: Push `moq-relay` to ~2k-3.5k instr/frame via one thread-per-core worker shell, lock-free SPMC fan-out, unboxed zero-copy egress, `io_uring`, and AF_XDP; push browser and native playback to hardware-floor glass-to-glass latency.
- **Full native Rattle exit, zero hand-maintained mirrors**: Move every crate, binary, and binding core out of hand-written Rust/TS into `#![never_panics]` `#![total]` native Rattle emitting `crates.io` Rust packages (`mir2rs`), browser/JS `wasm32` (`snek js` / `mir2llvm`), C/C++/Python bindings (`snek ffi`), and standalone native executables with thin OS/GPU/audio foreign shims (keeping only `rind` for Lean-verified crypto/TLS).
- **Prove everything, 10-minute merges, worth-it compute**: Formal proofs (Rattle MIR, `klaw`, Verus, Kani, Agda), deterministic `kio` simulation, metamorphic oracles, fuzzers, and diff-scoped merge gates replace slow ceremony and prose rules. `main` merges take 10 minutes tops and every second of compute must earn its keep: expensive proofs, heavy tests, and expensive checks run asynchronously to block releases (`release-gate` / `stable` / Nightly) rather than `main` merges, and low-signal checks get cut; staged rollouts and instant rollback make mistakes cheap so autonomous agents ship and rewrite fearlessly.
- **Win unfair-advantage workloads**: Beat WebRTC and LL-HLS on voice/multimodal AI, interactive worlds, robotics, viewer-side composition, and broadcast TV, proven by open bufferbloat benchmarks.

## Anti-Goals

- **No static HTTP**: Focus on live data and streams, not static file serving or immutable HTTP caches.
- **No internet P2P**: LAN P2P belongs; internet traffic uses relays so it fans out.
- **No relay business logic**: Never parse codecs, inspect payloads, or break E2EE.
- **No special client/relay divide**: Clients and relays should not be special and should operate the same way; avoid client-only or relay-only protocol rules and invariants where uniform behavior works.
- **No head-of-line blocking (stream everything, never block)**: Every group travels on its own unidirectional stream and frames forward as they arrive, whether live, cached, or historical; never serialize groups onto one stream, buffer a whole group before forwarding, or hold back ready data behind a slow or missing neighbor, except where a published or IETF wire version requires otherwise. Bound concurrency with transport flow control, not protocol-imposed ordering.
- **No mutable sync or wildcards**: Immutable by identity only: no CRDTs, cache invalidation, or wildcard grants.
- **No N:M push flooding**: Push is N:1 anycast; fan-out pairs N:1 push with 1:N pull.
- **No DRM or legacy-TV baggage**: Keep DRM on an existing HLS stack; legacy players use `moq export hls`.
- **No C/FFmpeg bloat, hand-maintained mirrors, or dead weight**: Skip heavy C toolchains and Electron; delete legacy engines, frozen wrappers, temporary shims, and tests that don't earn their keep rather than bolting onto weak foundations.
