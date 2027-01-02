# [M] Spike: AF_XDP kernel-bypass QUIC socket backend for moq-relay

## Goal

Deliver a measured keep/drop verdict on adding an opt-in Linux `AF_XDP` zero-copy UDP socket backend (XDP UMEM rings over native Rattle `[foreign]` syscalls) beneath native Rattle `kuic` (`moq-dev/kuic`) and the native Rattle `moq-relay` thread-per-core worker shell ([native-relay-binary.md](/quest/parked/rattle-native-exit/native-relay-binary.md)) once [relay-fast-path](/quest/0.23.x/relay-fast-path/README.md) pushes userspace below `<10k instr/frame`, targeting `VISION.md`'s `~2k–3.5k instr/frame` hardware floor while passing all non-QUIC/TCP/ICMP traffic cleanly to the host kernel stack.

Non-goals: building a throwaway Rust `rs/moq-xdp` crate over `rs/moq-uring` (retired by [extract-kuic-repo](/quest/0.24/extract-kuic-repo/README.md) and [native-relay-binary.md](/quest/parked/rattle-native-exit/native-relay-binary.md)); running before userspace `relay-fast-path` crosses `<10k instr/frame`; breaking non-Linux builds or requiring `AF_XDP` on default deployments; building a custom TCP/IP stack in userspace (non-QUIC traffic stays on the kernel stack via `XDP_PASS`); changing QUIC or MoQ wire protocols or breaking public APIs.

## Plan

Planned 2027-01-01 (maintainer, `/quest-plan` vision backlog audit) and retargeted 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from Rust `rs/moq-uring`/`rs/moq-xdp` to `parked/rattle-native-exit/` on top of native Rattle `moq-relay` and `moq-dev/kuic` so we do not build a throwaway Rust XDP backend right as `moq-uring` extracts and `moq-relay` exits Rust.

### What to prototype and measure

1. **Confirm the `<10k instr/frame` userspace gate:**
   - Check the post-[relay-fast-path](/quest/0.23.x/relay-fast-path/README.md) and post-[native-relay-binary.md](/quest/parked/rattle-native-exit/native-relay-binary.md) `just bench-profile instructions` (`chat`, `fanout`, `video`) breakdown between userspace and kernel UDP (`udp_sendmsg`/`udp_recvmsg`/GSO). If kernel UDP is not a major remaining share, record a drop/defer verdict immediately.
2. **Minimal `AF_XDP` socket backend prototype (native Rattle `[foreign]` XDP/UMEM seam in `moq-relay` / `moq-dev/kuic`):**
   - Implement the thread-per-core socket backend seam on native Rattle `moq-relay` + `moq-dev/kuic`'s native Rattle `kuic` (coordinating with `moq-dev/kuic` if the generic `AF_XDP` UMEM ring belongs in `kuic-sock`).
   - Attach a tiny XDP steering program redirecting only configured QUIC UDP listen port(s) (`XDP_REDIRECT`) to per-worker `AF_XDP` sockets bound 1:1 to NIC RX/TX queues, while returning `XDP_PASS` for every other packet (HTTPS/WebSocket TCP, ICMP, SSH, ARP/NDP, cluster health).
   - Map fixed-size UMEM frame rings directly onto `kuic`'s borrowed RX decrypt path and caller-owned TX lease contract from [uring-zero-copy-tx.md](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md), preserving bounded peer receive budgets and clean ring reclamation on drop/close.
   - Define the exact Linux capability & NIC-driver boundary (`CAP_NET_RAW`/`CAP_BPF`, `XDP_ZEROCOPY` vs `XDP_COPY`, fail-loud at startup when explicitly configured on unsupported hardware rather than silent runtime fallback per `AGENTS.md`).
3. **Paired benchmark & keep/drop verdict:**
   - Measure paired `just bench-profile instructions`, `just bench-runtime`, and single-core uncapped bulk throughput (`AF_XDP` vs `io_uring`) on real NIC hardware supporting `XDP_ZEROCOPY` (plus a deterministic `veth`/copy-mode integration test verifying QUIC handshake, fanout, graceful shutdown, and `XDP_PASS` coexistence with HTTPS/TCP on the same port).
   - Record a clear **keep** or **drop** verdict comparing instructions/frame against the `~2k–3.5k instr/frame` target and operational complexity; on a keep verdict, land the opt-in feature-gated backend directly or file focused production-hardening follow-up issues.

Public API: none (spike; opt-in feature-gated Linux backend if kept). Wire: none.

## Required

- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - must first bring userspace below `<10k instr/frame` so kernel UDP overhead dominates
- [Build moq-relay as a standalone native Rattle binary with io_uring, SCM_RIGHTS, Landlock, and rind-c](/quest/parked/rattle-native-exit/native-relay-binary.md) - establishes the native Rattle `moq-relay` worker shell this `AF_XDP` backend plugs into

## Related

- [Zero-copy RX and worker-fused TX in moq-uring](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md) - defines the caller-owned TX buffer lease contract reused by UMEM rings

## Hosts

- linux - `AF_XDP` sockets and XDP packet steering are Linux-only
