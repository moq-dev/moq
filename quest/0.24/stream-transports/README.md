# Stream transports

## Goal

Cut relay CPU and idle per-connection memory for qmux sessions over WebSocket,
with no wire change. The baseline benchmark and single-task `qmux` driver have
landed; the remaining active scope here is replacing `tungstenite` with a minimal
sans-IO RFC 6455 framer in `qmux` ([ws-sansio-framer](/quest/0.24/stream-transports/ws-sansio-framer.md))
to eliminate per-connection read/copy buffer overhead and keep `qmux` compatible
with future `moq-uring` provided-buffer slabs (the separate `io_uring` TCP ring
port was deferred in backlog cleanup).

Out of scope: h2 or h3 WebSocket, permessage-deflate, and any wire change.

## Plan

Facts from the 2026-10-22 audit, so quests don't re-litigate them:

- `just bench-relay` runs `chat` and `fanout` over QUIC and qmux over `ws://`,
  `wss://`, `tcp://`, and `tls://`, reporting relay CPU per delivered frame and
  per Gbps; `just bench-profile` takes the transport as its last argument. The
  qmux micro-bench (`rs/qmux/examples/bench.rs`) echoes one message at a time
  over loopback, swept over transport x sessions x message size, and reports
  process CPU per message, which is one record up to the 16382-byte default
  maximum record size. `bench/workloads/README.md` and `bench/rust/README.md` cover them.
- The relay accepts WebSocket through axum and hyper (`axum-server`,
  tokio-rustls), answers the upgrade itself, and hands the upgraded socket to
  qmux (`rs/moq-relay/src/websocket.rs`). Since
  [moq-dev/moq#7494](https://github.com/moq-dev/moq/pull/7494) the relay
  compiles one tungstenite, 0.30, and since
  [moq-dev/moq#8300](https://github.com/moq-dev/moq/pull/8300) qmux's public
  API names no tungstenite type.
- tungstenite itself costs a zero-filled read buffer (16 KiB since
  2026-11, 128 KiB before), a copy into its `out_buffer` on write, and a
  memmove after a partial write. qmux copies each message out of that read
  buffer, so a record never pins it.
- Before the driver, qmux wrapped the socket in a split BiLock, a `ws_pump`
  task, an `mpsc` channel, a `run_reader` task taking the session `Mutex` per
  record, and on TCP a `tokio::io::split` with a `reader_loop` task, all
  hard-wired to tokio. #7494 replaced them with one caller-spawned `Driver`
  (`rs/qmux/src/driver.rs`) that owns the socket and needs only
  `tokio::io::{AsyncRead, AsyncWrite}`, so a worker's local task set can run
  it. That driver is the ring port's prerequisite, and it has landed.
- WebSocket framing is message-oriented: one Binary message is one qmux
  record (one frame on qmux-00), at most `max_record_size` (16382 by
  default), and Text is a protocol violation. The browser
  (`js/qmux/src/web-socket-stream.ts`) masks every frame and picks its own
  fragmentation, so a server still unmasks and reassembles continuations.

Measured 2026-10-28 on the 24-core `desktop`, with other agents running
(load near 10), so read shares rather than absolute numbers. Shares come from
`perf` at 999 Hz on profiling builds with frame pointers, each sample charged
to the innermost layer that owns it; syscalls and allocator calls are charged
to themselves.

qmux micro-bench, 1024 B echo, 16 and 256 sessions:

| Transport | CPU per record | Syscalls | tungstenite | TLS | qmux session | kuic mux | tokio | split | mpsc | allocator |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| tcp | 2.4 / 3.2 us | 52 / 52% | | | 16 / 18% | 10 / 10% | 12 / 10% | 1 / 1% | 3 / 3% | 2 / 2% |
| tls | 3.1 / 5.1 us | 44 / 44% | | 16 / 13% | 14 / 14% | 9 / 9% | 9 / 9% | 1 / 2% | 2 / 3% | 2 / 2% |
| ws | 4.5 / 10.0 us | 33 / 26% | 32 / 43% | | 11 / 9% | 8 / 5% | 8 / 7% | 4 / 4% | 1 / 2% | 1 / 1% |
| wss | 5.2 / 15.1 us | 30 / 27% | 29 / 32% | 11 / 7% | 9 / 11% | 6 / 7% | 7 / 5% | 3 / 4% | 1 / 3% | 3 / 1% |

Relay `chat` (one publisher, 2,000 viewers, 20,000 frames/s delivered) on 4
Tokio workers: QUIC costs 94 us of relay CPU per delivered frame, `ws` 33,
`wss` 35, `tcp` 30, and `tls` 31. Over the stream transports, moq-net takes
36-41% of relay CPU, kio 19-22%, syscalls 14-16%, kuic 7%, the qmux
session 6-7%, tungstenite 5% (ws and wss), TLS 2-3%, the allocator 3%, the
split at most 2%, and `mpsc` under 0.5%.

What that says, layer by layer:

- **tungstenite** is the largest transport cost on WebSocket, and almost all of
  it is one thing: its read buffer is resized with zeros to its full capacity
  (`read_buffer_size`, 128 KiB) on every read attempt, including one that
  returns `WouldBlock`. That is 29-43% of the micro-bench and grows with the
  session count, but 5% of relay `chat`, where only the publisher's socket is
  read. Its `out_buffer` copy and memmove do not register.
- **The split, pump, channel, and mutex hops** are small: the BiLock 3-4% on
  WebSocket, `tokio::io::split` 1-2% on TCP, `mpsc` 1-3%, and the session
  `Mutex` never contends on one thread, so it shows only inside the session's
  own 9-18%.
- **Per-record allocations**: the allocator is 1-3% everywhere.
- **TLS**: 7-16% of the micro-bench, 2-3% of relay `chat`.
- **Syscalls** are a quarter to a half of the micro-bench, where every record
  costs a send and a read, and 14-16% of relay `chat`. That is the ring's
  target.

The driver, measured 2026-11-01 on the same host, oversubscribed throughout (load
17-34 on 24 cores), so CPU time per message swung 2-3x between rounds. The qmux
micro-bench therefore records user-space instructions per message, pinned to one
E-core under `perf stat`, differencing a 0.25 s and a 5 s run to cancel setup.
Against the base, every case runs fewer: tcp 13-18%, tls 6-14%, ws 17-21%, and wss
1-13%, the smaller numbers at 16000 B where TLS dominates. Syscalls per message
(strace, 16 sessions, 1024 B) stayed at about 2.55 on every transport.
Instructions undercount tungstenite's zero-fill (`rep stos` is one instruction),
so it is not the post-driver CPU attribution the codec gate asked for; the
maintainer retired that gate without it on 2026-12-07, judging tungstenite's
pre-driver 5% share too small to justify a hand-rolled codec, and deleted
`codec.md`. Two
paired relay runs (`chat` and `fanout` on `ws`, `wss`, `tcp`, `tls`) were
inconclusive: the QUIC control, untouched by the driver, moved -8% to +25%, and
most cases changed sign between runs. Only `tls` `fanout` rose in all six pairs
(+7% to +44%). Re-measured the same day with three more interleaved runs of six
pairs each (`tls` only, load 9-17), that rise was noise: CPU per delivered
frame moved by a median of -16%, +1%, and -8% per run, 11 of 18 pairs fell, and
pairs ranged from -41% to +106%, while the QUIC control ranged from -12% to +41%.

Decisions (2026-10-22), each with its reason:

- **Measure, then decide.** The bench lands first, and every quest records a
  before/after against it, per the perf line's rule.
- **qmux owns the socket, no wire change.** The win comes from removing the
  split, pump, channel, and per-record allocations, not from swapping one
  codec for another.
- **The driver goes ahead without a gate.** It is the ring port's
  prerequisite. It is still measured.
- **The codec waits for a verdict.** It replaces tungstenite only if the
  bench attributes a material share to tungstenite once the driver has
  landed. tungstenite runs over any tokio-IO stream, the ring's included, so
  the codec is not on the ring's critical path. Retired 2026-12-07
  (maintainer, backlog audit): ✅ drop the codec without the post-driver
  measurement (rejected: keeping `codec.md` behind the gate). Superseded
  2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ replace
  `tungstenite` with a minimal sans-IO RFC 6455 framer directly in `qmux` for
  `moq-uring` provided-buffer compatibility and idle WebSocket RAM density; see
  [Replace tungstenite with a sans-IO RFC 6455 framer in qmux](/quest/0.24/stream-transports/ws-sansio-framer.md).
- **The ring line moved into this line.** io_uring pays far more for TCP than for
  UDP, so it no longer waits on fleet demand. Its ablation picks mechanisms;
  it no longer gates the line. This is a deliberate exemption from the perf
  line's "a measured no-win abandons the quest" rule (reaffirmed in review):
  the ring is where the relay's media path is heading, and putting stream
  sessions on the same pinned thread as QUIC ones is the goal in its own
  right. The before/after is still recorded.
- **The ablation reuses the bench harness** rather than building a second
  one.
- **Ranked second in the perf line**, after kio channel contention, which is
  the largest cost measured so far.

Moved to lab 2026-11-12 (maintainer, /quest-audit): measured transport work with no wire change.

Decided 2026-10-31 (maintainer), in
[moq-dev/moq#7086](https://github.com/moq-dev/moq/pull/7086):

- **`just bench-relay` keeps all five transports by default, `tls` included.** A base
  without `listen.tcp.tls`, such as `origin/release` today, fails at its first
  `tls` case, so pass `"quic ws wss tcp"` until a release includes it
  (`bench/workloads/README.md`). Probing the base relay first would mean building it
  before its rounds, and a QUIC-only default would hide the transports this line
  measures.
- **The longer bench is accepted.** The relay phase grew from 2 cases to 11,
  about 15 minutes against a base at 3 rounds; the transport argument narrows a
  run when that matters.
