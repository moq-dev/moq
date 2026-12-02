# [XL] Opt-in Linux AF_XDP QUIC UMEM backend and multi-buffer VAES

## Goal

Once the [relay data-plane fast path](/quest/m4/relay-fast-path/README.md) cuts userspace below ~8k to 10k instructions/frame so Linux UDP/IP kernel overhead dominates small-packet fanout, add an opt-in Linux `AF_XDP` zero-copy UMEM QUIC worker backend plus 4x/8x multi-buffer VAES/AVX-512 sealing across fanout waves, cutting total relay cost to ~2k to 3.5k instructions/frame (~55x to 100x below baseline) and 40 to 80+ Gbps/core on bare-metal edge hosts.

Non-goals: replacing `io_uring` or `tokio` as the default backend; DPDK; client-side `AF_XDP`; silently falling back to kernel sockets when `AF_XDP` is explicitly enabled and fails to attach.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- ✅ Gate `AF_XDP` QUIC behind the userspace fast path (`m4/relay-fast-path/`) rather than building kernel bypass while userspace still spends 164k+ instructions/frame (rejected: userspace only without `AF_XDP`).
- ✅ Keep wire changes out until post-stack evidence: only revisit `lite-08` wire amortization if relay or browser `WebTransport` profiles after `m4/relay-fast-path` and this quest still show per-group stream creation or `MAX_STREAMS` as a top bottleneck (rejected: rotating track streams in `lite-08` now).

Approach:

1. **Profile gate first**: After [relay-fast-path](/quest/m4/relay-fast-path/README.md) completes, measure kernel UDP/IP share (`just bench-profile instructions` + `cpu` on `chat` and `fanout-heavy` over a real NIC or veth). Proceed only if kernel packet I/O is a dominant remaining cost (>35% of CPU).
2. **Reuse `kuic-sock` AF_XDP UMEM primitive**: Share the no-C-dep Rust BPF/UMEM setup with [User-space TCP](/quest/m5/userspace-tcp/README.md) if it has landed; otherwise build the minimal XDP redirect program and UMEM ring wrapper there. Redirect only the configured UDP listener port, passing other traffic to the kernel. An XSK redirect can only target a socket bound to the ingress device and queue. Prove that packets reach the CID owner even when RSS sends a rebinding or an extra QUIC path to a different queue. Measure any worker handoff as part of the backend cost. See the [kernel XSKMAP docs](https://docs.kernel.org/networking/af_xdp.html#xskmap-bpf-map-type-xskmap).
3. **Zero-copy UMEM QUIC TX/RX**: Encrypt 1-RTT packets directly into NIC TX ring UMEM frames using cached link, IP, and UDP headers sized for the transmit path's address family. Refresh the path's headers on neighbor or route changes, and decrypt RX UMEM frames in place. If QMux TCP and QUIC share an interface, prove that the two redirects coexist or fail startup without replacing the program already attached.
4. **Multi-buffer batched AEAD**: Establish upstream `rind` support for 4x/8x parallel AES-GCM sealing before relying on it. The current `rind::aead::Key` seals one buffer per call. On supported CPUs, batch across a fanout wave and compare ciphertext and tags byte for byte against single-packet sealing (including multipath's per-path nonces if [QUIC multipath core](/quest/m3/quic-multipath/core.md) has landed).
5. **Opt-in config, fail loud**: Configured explicitly per listener (`interface` + `xdp`), failing startup if the program or XSK rings cannot attach or the NIC cannot bind in zero-copy mode. An ordinary AF_XDP bind may select copy mode. Exercise the packet path in privileged veth/netns tests and verify zero-copy mode and throughput on a physical NIC with driver support, as described in the [kernel AF_XDP docs](https://docs.kernel.org/networking/af_xdp.html#xdp-copy-and-xdp-zerocopy-bind-flags).

Public API: opt-in relay listener config for `AF_XDP` QUIC. Wire: none.

## Hosts

- linux - AF_XDP, zero-copy UMEM, and XDP BPF programs are Linux-only

## Required

- [Relay data-plane 10x to 100x fast path](/quest/m4/relay-fast-path/README.md) - must bring userspace below ~10k instructions/frame so kernel UDP/IP becomes the bottleneck

## Related

- [User-space TCP](/quest/m5/userspace-tcp/README.md) - shares the `kuic-sock` AF_XDP / UMEM primitive
- [Shard the relay by default](/quest/m5/shard-default.md) - thread-per-core worker and RSS/CID steering alignment
- [A physical-NIC peer for the zero-copy sweep](/quest/m5/zero-copy-peer.md) - physical NIC hardware for real zero-copy measurements
