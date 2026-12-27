# [S] Audit io_uring drain socket release and verify port ownership

## Goal

Audit `io_uring` relay worker teardown to rule in or fix any listener socket surviving `Relay::run`, and make `runtime_uring::uring_workers_drain_on_the_trigger` (`rs/moq-relay/tests/integration/runtime_uring.rs:328-405`) reuse the integration crate's `/proc/self/fd` socket-inode helpers (`bound` and `open_sockets` from `rs/moq-relay/tests/integration/embed.rs`) to record the relay's listener socket inodes on `port` while serving and verify every recorded inode is gone after `Relay::run` returns, without falsely blaming a sibling test thread or unrelated process that claims the freed ephemeral port.

Non-goals: adding bind retry loops, sleeps, or raised timeouts; skipping or weakening the listener-release invariant; changing public APIs or wire behavior.

## Hosts

- linux - io_uring relay integration tests compile and run only on Linux

## Plan

Imported 2026-12-27 from [#14401](https://github.com/moq-dev/moq/issues/14401) (observed on Linux while running `quest gate cargo test -p moq-auth -p moq-net -p moq-relay` during [#14392](https://github.com/moq-dev/moq/pull/14392): `runtime_uring::uring_workers_drain_on_the_trigger` panicked at `rs/moq-relay/tests/integration/runtime_uring.rs:404:52` with `a worker still holds the QUIC port: Os { code: 98, kind: AddrInUse }` after both GOAWAYs and `Relay::run` joined cleanly).

Decided 2026-12-27 (afk, /quest-afk): fold [#14401](https://github.com/moq-dev/moq/issues/14401) into `test-flakes-10` as one `[S]` Linux quest that audits `io_uring` worker teardown for surviving listener file descriptors before replacing the fragile ephemeral-port rebind with the integration crate's `/proc/self/fd` socket-inode release helpers (`bound` and `open_sockets` from `embed.rs`) (rejected: retrying `UdpSocket::bind`, which masks real leaks and violates `test-flakes-10` rules; reading `/proc/net/udp`, which `embed.rs:46-49` documents as skipping rows under socket churn; leaving the unguarded ephemeral rebind in place, which blames our workers when another concurrent process or test claims the freed port).

### Code context

- `rs/moq-relay/tests/integration/runtime_uring.rs:328-405` (`uring_workers_drain_on_the_trigger`): binds an ephemeral loopback port (`127.0.0.1:0`, 2 workers), drains an established session and a mid-drain arrival via `trigger.start()`, awaits `running` (`Relay::run`), and then calls `std::net::UdpSocket::bind(("127.0.0.1", port))` at `:404` assuming `AddrInUse` proves a worker still holds the port.
- `rs/moq-relay/src/relay.rs:1006-1056`: `Relay::run` drops `running` and awaits `teardown(...)`, which runs `cluster.close`, `server.close`, `peers.close`, `workers.shutdown`, and `uring.shutdown` in sequence before returning.
- `rs/moq-relay/src/uring.rs:142-146, 224-239, 434-476, 588-669`: `Workers` holds `_group: kuic_sock::shard::Bound` (`:145`), clones each member via `group.member()` and wraps it in `moq_uring::udp::Bound` + `moq_uring::quic::demux::Port::new(&server.demux, &socket)` (`:224-239`). `Spawned::shutdown` (`:462-464`) -> `Workers::shutdown` (`:434-441`) signals worker stops, joins every worker thread on `spawn_blocking`, and drops `self` (including `_group`). Each worker thread (`serve_worker`, `:588-669`) runs `worker.block_on(stop.wait())` and drops `moq_uring::Worker` (whose `Drop` at `rs/moq-uring/src/worker.rs:622-667` cancels pending recv/futex ops, drains teardown up to `TEARDOWN_TIMEOUT`, and clears `spawns` and `tasks`).
- `rs/kuic-sock/src/shard.rs:271-297, 321-338`: `Bound` retains every member `UdpSocket` in `slots` alongside `_lock: Option<Lock>` (declared first so the lock drops first), and `member()` clones handles with `try_clone()`. The kernel releases `port` only after every cloned fd (`Bound.slots`, each worker's `moq_uring::udp::Socket` and ring ops, and any `demux` or `handoff` handle) is closed.
- `rs/moq-relay/tests/integration/embed.rs:41-109, 331-347`: already implements `bound(kind, port)` and `open_sockets()` directly over `/proc/self/fd` (avoiding `/proc/net/udp`, which `:46-49` documents as skipping rows under socket churn) and uses `owned.is_disjoint(&open_sockets())` after `run` in `embed_and_stop` (including two `io_uring` workers at `:403`). Note that `bound()` at `:64` briefly calls `F_DUPFD_CLOEXEC` on every open fd in the process, including sibling tests' listener sockets under multi-threaded `cargo test`.

### Approach

1. **Audit every listener fd path across `io_uring` teardown**: trace every handle that owns or clones a UDP socket on `port` (`kuic_sock::shard::Bound.slots`, each worker's `moq_uring::udp::Socket` and `io_uring` operations during `Worker::drop` at `rs/moq-uring/src/worker.rs:622-667`, checking whether `TEARDOWN_TIMEOUT`, uncancelled ops, or lingering `Handle`/`Endpoint`/`demux::Port` tasks can retain an fd after `join`, plus `Relay`'s `demux`/`srt` handles and `handoff::Sockets`). Also rule in or out the test-only descriptor duplicate in `rs/moq-relay/tests/integration/embed.rs:64` (`bound()` calling `F_DUPFD_CLOEXEC` across all process fds while a sibling test's relay is closing, which can briefly pin both the port and the recorded inode past `Relay::run` returning under multi-threaded `cargo test`). If any listener socket can survive `Relay::run` (in production teardown or via cross-test fd duplication), fix that cause first and lock it in with a deterministic test that fails before the fix.
2. **Reuse `bound` and `open_sockets` from `embed.rs` in `uring_workers_drain_on_the_trigger`**: move `bound` and `open_sockets` from `rs/moq-relay/tests/integration/embed.rs:41-109` to the integration crate root (do not add a second `/proc/net/udp` reader, which skips entries under socket churn) and call them from both `embed.rs` and `uring_workers_drain_on_the_trigger`. Record the relay's non-empty UDP socket inode set via `bound(socket2::Type::DGRAM, port)` while serving, and assert `owned.is_disjoint(&open_sockets())` once `running.await` returns (reporting any surviving inodes if a leak occurs). Checking recorded inodes avoids false positives under multi-threaded `cargo test` when a sibling test thread rebinds the freed ephemeral port.
3. **Distinguish an unrelated occupant without hiding leaks**: add focused deterministic checks alongside the drain path:
   - a negative check proving that retaining a fd with one of the recorded socket inodes (for example, holding a cloned handle) fails the release assertion;
   - an unrelated-occupant check (binding a fresh `UdpSocket` on `port` after shutdown, which receives a new kernel socket inode) proving the release check passes when another thread or process claims the freed port, while keeping the normal drain path proving complete listener release.
   Never add bind retry loops or sleeps.
4. **Verify**: run `quest gate cargo test -p moq-relay --test integration runtime_uring` on Linux and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14401](https://github.com/moq-dev/moq/issues/14401)
