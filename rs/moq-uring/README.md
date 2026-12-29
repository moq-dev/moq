[![Documentation](https://docs.rs/moq-uring/badge.svg)](https://docs.rs/moq-uring)
[![Crates.io](https://img.shields.io/crates/v/moq-uring.svg)](https://crates.io/crates/moq-uring)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-uring

Experimental Linux io\_uring support for the native MoQ stack: a
thread-per-core `Worker` that owns a `SINGLE_ISSUER | DEFER_TASKRUN |
COOP_TASKRUN | TASKRUN_FLAG` ring, a userspace timer queue on `kio::clock`, a
local (`!Send`) task set, and the UDP sockets bound through it.

- **Receive**: one persistent multishot `recvmsg` per socket, fed from a
  registered provided-buffer ring of worst-case-sized buffers (one per
  completion), with `UDP_GRO` coalescing. Received packets borrow the pool and
  hand the space back on drop, which is also the receive-side backpressure.
  Incremental consumption (`IOU_PBUF_RING_INC`) cannot back a multishot
  `recvmsg`: the kernel faults the receive once a buffer's leftover tail is
  smaller than the recvmsg header.
- **Send**: `sendmsg` with an explicit `UDP_SEGMENT` control message per call,
  staged in a fixed pool of buffers owned by id and released on completion
  (the shape a later `SENDMSG_ZC` needs).
- **Timers**: a `kio::clock::Deadlines` queue the worker advances once per
  turn, from its one clock read; the earliest deadline rides `io_uring_enter`
  as an absolute timeout. Zero timeout SQEs. The queue is the worker's ambient
  clock, and `Handle::run` drives MoQ with it and a single timer.
- **Turns**: each turn reaps and dispatches completions first, then polls the
  root future and runs passes over the woken tasks until a pass wakes nothing
  or four have run, then parks or submits. So a received
  datagram's routing, its connection's processing, and the reply that stages
  are carried by the one enter that follows. A connection stages a bounded
  number of GSO trains per turn, then yields its backlog to the next turn.
- **Parking**: a futex word per worker. Remote wakes are an atomic store, plus
  one `futex(2)` wake only while the worker is actually parked (a `FUTEX_WAIT`
  SQE armed on the word).
- **QUIC**: a sans-IO QUIC stack over that UDP path. A `quic::Endpoint` serves
  many connections on one socket, demuxed by connection id (dials share the
  socket with accepts, ids rotate as peers consume them, unknown versions get a
  version negotiation packet). Native peers speak raw QUIC: the ALPN carries
  the application protocol.
- **WebTransport**: browsers negotiate `h3` and `quic::web::Request` runs the
  HTTP/3 CONNECT handshake (SETTINGS, subprotocol selection, capsule close)
  over the same driver via `web-transport-proto`. `quic::web::Session` is
  a raw or web transport (`Session::raw`) implementing moq-net's poll traits directly.
  moq-net boxes the transport with a native `Send` bound, so wrap the session in
  `transport::Local::new(session)`, which checks the thread on every use, before
  `connect`/`accept`. They return the
  session and its driver; poll the driver or await it inside a `Handle::spawn`
  task to run it on the worker. Web mode maps stream and close codes through the
  HTTP/3 error space.
- **qlog**: `quic::qlog::Sink` points a group of workers at a directory and
  `quic::transport::Config::qlog` turns capture on. The pinned worker never writes to
  the file: the QUIC stacks want a `Send + Sync` writer, which cannot hold the
  worker's `!Send` ring handle, so a trace is staged in memory and handed to
  one background thread for every worker sharing the sink.
- **Metrics**: a set of relaxed atomic counters per worker, read from any
  thread through `metrics::Metrics::snapshot`. Buffer-pool health (`ENOBUFS`,
  provided-buffer exhaustion, TX-pool stalls), batch effectiveness (datagrams
  per receive and per send), ring traffic (submissions, completions,
  `io_uring_enter` calls), and scheduling (turns, task passes, parks, remote
  futex wakes, timer churn). A turn that parks carries its staged SQEs in that enter;
  notified turns enter only for staged SQEs, deferred completion work, or CQ
  overflow. `sq_full_enters` counts queue-pressure enters. `sqes` and `cqes`
  are fixed histograms of submissions accepted and completions made visible
  by each enter, including zero, with boundaries at 0, 1, powers of two
  through 256, and infinity. Pass a `metrics::Metrics` to `Config::metrics` to
  hold a copy on the thread that spawned the worker, or read the worker's own with
  `Handle::metrics`. `moq-relay` publishes them at `/metrics` on its internal
  listener.
- **Identity**: the socket names its worker. `Handle::udp` adopts a lone
  `UdpSocket` or a member of a completed `kuic-sock` steered `SO_REUSEPORT`
  group (`udp::Bound`), and a `quic::Endpoint` built on it runs its demux and
  every connection driver on that worker, whichever handle built it. A member
  brings its slot along, so every issued connection id leads with the group's
  steering byte and the kernel keeps a connection (and a cluster dial's
  responses) on the worker that owns it. An endpoint on a dropped worker is
  refused.
- **Shared port**: name a `quic::demux::Port` in an endpoint's config and its
  socket also carries WebRTC and SRT, which reach stacks on any thread through
  `kuic-sock`'s feeds. The split runs inline in the receive, so QUIC never
  leaves its worker, and only what is not QUIC's is copied to a bounded queue,
  or dropped and counted. An answer waits in a 1 MiB queue on the worker that
  receives its flow, an eighth of it at most per destination, and takes at most
  32 send buffers at a time, so a media burst never holds up QUIC's. A full queue
  drains to half before its senders wake, as a kernel socket does.

Requires **Linux 6.12**; `Worker::new` refuses older kernels with a legible
error rather than degrading (note that default container seccomp policies
block io\_uring entirely). There is no fallback here: older kernels keep using
the tokio stack.

## Backends

The `quic` module uses the sans-IO [kuic](https://github.com/moq-dev/moq/tree/main/rs/kuic) stack with rustls.
The `quic` feature is enabled by default and remains optional so the worker,
timers, and UDP socket can be built without QUIC.

| Feature | Stack | TLS |
|---|---|---|
| `quic` (default) | [kuic](https://github.com/moq-dev/moq/tree/main/rs/kuic) | rustls |

Building without default features leaves the `quic` module out entirely.

```bash
just rs uring
```

`moq-relay` always builds it on Linux and serves from it with `--runtime-io-uring`.

qlog capture writes one file per endpoint on the accept side and per dial on
the connect side.

## Validation

`tests/integration/backends.rs` runs `moq-tokio`'s transport contract
(`rs/moq-tokio/tests/contract`) over this crate's sessions: raw QUIC between two of
this crate's endpoints, and WebTransport against a tokio peer in both directions. It
covers streams, datagrams, credit, close codes, and a full moq-lite session, plus an
HTTP/3 peer driven by hand.
`tests/integration/session.rs` runs full moq-lite sessions through
`quic::Endpoint` (including two clients demuxed on one server socket), and
`tests/integration/endpoint.rs` covers the endpoint mechanics (dial+accept on one socket,
version negotiation, the dial-only refusal), `tests/integration/workers.rs` runs a
steered two-worker reuseport group serving one port across threads,
`tests/integration/demux.rs` shares that port with WebRTC and SRT, whose own
stacks run on a relay's workers in `moq-webrtc`'s and `moq-srt`'s tests, and
`tests/integration/web.rs` measures the WebTransport handshake's flights and what stalled headers cost. All of them skip (loudly) below the kernel floor. CI runs them
on `ubuntu-24.04-arm`, whose kernel clears it, with `CI_STRICT=1` refusing a
skip, in the nightly `rs uring` job.

## Benchmarks

`udp_tokio` and `udp_uring` are the disposable syscall-level matrices from the
first spike (recv batching x GRO x GSO, epoll vs io\_uring); see git history
for their methodology. `echo_quic` is the ablation matrix over the real
worker: the same QUIC echo with receive batching, GRO, and GSO toggled one
at a time. `worker_turns` sweeps sockets against datagrams per burst for UDP,
and connections against reply bytes for QUIC request/reply.
The QUIC client and server run as worker tasks; the root only waits for a
measurement to finish. The worker's counter deltas per round are swole counters,
reported beside each time, including in the nightly `rust-shared` group's swole report.
`shared_port` sweeps WebRTC flows against workers for the round trip through a feed on
another thread and for a burst that fills the workers' queues, and QUIC sessions against
workers with the port split and not.

```bash
just bench -- -p moq-uring --bench udp_tokio --bench udp_uring
just bench -- -p moq-uring --bench echo_quic --bench shared_port
```

`benchmark_socket_queues` (ignored integration tests, run nightly) attributes
UDP loss between a sender and a steered worker group, on this ring and on
kuic-sock's `recvmmsg` under Tokio. It sweeps the kernel queue, the receive pool
depth, workers, flows and GSO one at a time across worker stalls, CPU
contention, sustained overload, and a rate-limited path with a deep finite
queue (moq-shaper). Each row accounts for every datagram: delivered, dropped
at a socket (`sk_drops` via `SO_MEMINFO`), dropped on the path, or
unattributed, beside `rx_enobufs`, peak queued bytes, delay and receive CPU.
`rx_enobufs` is pool starvation, which leaves datagrams queued in the socket:
with a 16-buffer pool it fired hundreds of times and dropped nothing.
Each sweep axis runs as a separate test within nextest's hang budget. Each
reserves the `io-uring` group's four slots so measurements do not compete.
All cells still run three rounds by default (`SOCKET_QUEUES_RUNS` overrides
the count), interleaving cells and receive paths within each axis.

```bash
just rs test -p moq-uring --release -E 'test(benchmark_socket_queues)' --run-ignored only --success-output immediate
```

## Parallel test runs

Linux 6.14 up to the 7.3 fix (backported to stable kernels) charges rings to
locked memory per user across processes, not per nextest run; other kernels
charge them to the memory cgroup.
Unit tests use 128 SQ entries and 512 CQ entries instead of the production
256/1024 geometry. Integration tests still exercise production rings.
The nextest group allows four ring tests per invocation. Each socket-queue
benchmark axis occupies all four slots, excluding other ring tests while measuring.

Other programs draw on the same budget. libuv gives every event loop a
256-entry ring of 28 KiB, and it creates these without checking
`UV_USE_IO_URING`. A desktop running nine agent sessions held 4 to 5 MiB of an
8 MiB limit before any test started, mostly in Node.js tool servers. A
production-geometry worker takes 36 KiB and a unit-test worker 20 KiB.
One `moq-uring` plus `moq-relay` test invocation needs about 0.5 to 1 MiB
of what is left. Count the rings with `ls -l /proc/*/fd 2>/dev/null | grep -c io_uring`.

The Rust recipes that run nextest use `sh/rs/nextest.sh`: local Linux shells raise their
soft locked-memory limit to the host's hard limit, while GitHub-hosted jobs
raise both to 64 MiB before launching nextest. A NixOS self-hosted runner
should set `serviceConfig.LimitMEMLOCK = "64M"` on its runner service.
For many simultaneous local checks, configure the same user limit through
PAM limits or the service that starts the development shell (for a systemd
user session, `LimitMEMLOCK=64M` in a `user@.service` drop-in); a Nix shell
cannot raise its inherited hard limit. Verify with `ulimit -Sl` and `ulimit -Hl`.
