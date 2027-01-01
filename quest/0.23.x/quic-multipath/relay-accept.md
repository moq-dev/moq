# [M] Relays accept QUIC multipath on tokio and io_uring

## Goal

A `moq-relay` (and any `moq-tokio` or `moq-uring` server) whose `[quic]` config
sets `max_paths` negotiates RFC 10069 multipath and accepts extra paths from
clients on both the tokio and `io_uring` runtimes, while leaving multipath off
by default when unset. Every CID issued for extra paths preserves the relay's
worker shard or QUIC-LB server ID, tokio relays accept extra paths over
`[listen.lb.forward]` and `preferred_address` (with `io_uring` parity covered
in [uring-routing](/quest/0.23.x/quic-multipath/uring-routing.md)), and
single-path relay throughput stays within noise.

## Plan

Split from the original `[L]` `paths-linux.md` so relay acceptance and
benchmarking land independently ahead of (and in parallel with) client drivers,
`io_uring` routing parity, and striping.

Recommended:

- Add typed `max_paths: Option<NonZeroU8>` (nested under `[quic]`, CLI flag
  `--quic-max-paths`, env `MOQ_QUIC_MAX_PATHS`) to `moq-tokio`'s QUIC config,
  forwarded to `kuic::transport::Config::max_paths` on both `moq-tokio` and
  `moq-uring` servers. Off (`None`) by default so connections that do not opt
  in stay on `Conn<One>`.
- Keep `receive_timestamps` on the relay's endpoint config if/when
  [quic-realtime](/quest/0.23.x/quic-realtime.md) enables it for a controller:
  single-path `Conn<One>` connections keep using receive timestamps while
  `Conn<Many>` suppresses them per connection until
  [receive-ts](/quest/0.23.x/quic-multipath/receive-ts.md) lands.
- Verify that every connection ID issued for extra paths carries the same
  worker shard byte (on both tokio workers and `io_uring` workers) or QUIC-LB
  server ID (on tokio relays) as path 0, and verify on our tokio relay that
  both the initial address and an advertised `preferred_address`
  (`listen.preferred_v4`/`preferred_v6`) accept an extra path with a CID issued
  for that path (RFC 10069 §2.2 reserves the preferred-address CID for path 0
  and does not guarantee simultaneous service unless proven on our server).
- Document `[quic] max_paths` and relay deployment requirements in
  `doc/bin/relay/config.md`: nothing extra on a unicast address,
  `[listen.lb.forward]` behind an anycast address or VIP, and
  `preferred_v4`/`preferred_v6` for cross-family paths (noting `io_uring`
  refuses `lb.id` and preferred addresses until
  [uring-routing](/quest/0.23.x/quic-multipath/uring-routing.md) lands).
- Integration tests:
  - On both tokio and `io_uring` relays (unicast): a relay with `max_paths`
    negotiates multipath and validates a client's second path (driven directly
    via `kuic` or a second local address), while a relay without `max_paths`
    leaves the client on a single path.
  - On tokio relays: two relays behind one address with `[listen.lb.forward]`
    forward an extra path's packets that land on the wrong relay to the
    connection owner, and an extra path targeting `preferred_address` validates
    alongside path 0. (`io_uring` `lb.forward` and `preferred_address` tests
    live in [uring-routing](/quest/0.23.x/quic-multipath/uring-routing.md).)
- Run step 4 of the [kuic performance procedure](/bench/kuic/README.md) in two
  runs:
  1. Regression check: one-path connections alone on both sides via
     `just bench-relay <merge-base> quic`, within noise.
  2. Head-only baseline: add a `bench/` relay workload mixing one-path and
     multipath-negotiated publishers on one relay and report what a deployment
     pays.

Public API: strictly semver-additive (`[quic] max_paths` on `moq-tokio` and
`moq-relay`). Wire: none beyond `kuic`'s RFC 10069 support.

## Hosts

- linux - `io_uring` relay tests and `just bench-relay` run on Linux

## Related

- [moq-uring relays support preferred_address and QUIC-LB forwarding](/quest/0.23.x/quic-multipath/uring-routing.md) - adds `lb.forward` and `preferred_address` to `io_uring` relays
- [Receive timestamps over multipath](/quest/0.23.x/quic-multipath/receive-ts.md) - lifts `Conn<Many>` receive-timestamp suppression
