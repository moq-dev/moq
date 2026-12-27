# kuic-sock

Socket and thread-per-core listener plumbing shared by the native MoQ
runtimes (`moq-tokio` and `moq-uring`).

- **`bind`**: dual-stack UDP/TCP binding with grown socket buffers, and
  `SO_REUSEPORT` for worker-per-core groups (Linux-only, refused loudly
  elsewhere).
- **`shard`**: forming and steering a reuseport group by QUIC connection id.
  `shard::bind` holds the port (probing and locking against a second same-UID
  group), binds every member in index order, and attaches a classic-BPF filter
  before any socket is released for serving. The bound group retains every
  member socket, so dropping one serving handle cannot renumber the survivors.
  A `Shard` names the slot a member holds, which the endpoint serving it names
  in every connection id it issues, alongside a marker no SRT data header
  carries (`kuic::RandomConnectionIdGenerator::set_shard`). Anything else
  on the port, including other protocols, hashes its source address and port
  onto one member of the newest generation. With `Config::handoff` the group
  holds a second generation for the process that replaces this one, which
  adopts every member by file descriptor and serves beside it, each
  generation keeping its own connections; `Bound::steering` sends new
  handshakes to either.
- **`fd`**: passing open sockets to another process over a Unix stream socket.
- **`cpu`**: pinning worker threads to cores.
- **`demux`**: classifying each datagram on a shared port by its first byte
  (RFC 7983), and an SRT caller's handshake by its header, so QUIC, the WebRTC
  media path (ICE, DTLS, RTP), and SRT share one socket, plus the pin table,
  the per-source queue the listeners divert through, and the feeds other stacks
  read and answer through. An answer leaves through the member that receives its
  flow. Every QUIC endpoint behind it turns QUIC-bit greasing off.
- **`udp`**: sending and receiving with GSO, GRO, and ECN, a hard fork of
  [quinn-udp](https://github.com/quinn-rs/quinn). All credit for it goes to
  the quinn developers; it stays under quinn's MIT or Apache-2.0 license. See
  [kuic](https://github.com/moq-dev/moq/blob/main/rs/kuic/README.md) for the upstream commit, carried changes,
  and how fixes are ported.

This is infrastructure, not an entry point: build against `moq-tokio` or
`moq-uring`, which own the worker groups formed from these pieces.
