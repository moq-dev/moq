# [S] kuic opens multipath to its users

## Goal

kuic's public API gains the multipath that
[failover](https://github.com/moq-dev/moq/pull/11395) builds crate-private:
the path limit in `transport::Config`, the `path` module, `Connection`'s path
methods and per-path stats, the five RFC 10069 frame counters in
`FrameStats`, `kuic::Transmit`'s local handle, and `kuic_sock::udp::Transmit`'s
egress interface index (`pub interface_index: Option<u32>` with
`#[non_exhaustive]`). Those two `Transmit` structs are the only breaking API
changes across `kuic` and `kuic-sock`, so landing both here in `0.23.0` keeps
[paths on Linux](/quest/0.23.x/quic-multipath/paths-linux.md) and
[striping](/quest/0.23.x/quic-multipath/stripe.md) 100% semver-additive in
`0.23.x`. The PR explains every row that rose, multipath's `*_negotiated*` rows
included, per [the kuic performance rule](/rs/kuic/AGENTS.md).

This is the sans-IO `kuic` and `kuic-sock` API surface only. Drivers, config,
and built binaries are
[paths on Linux](/quest/0.23.x/quic-multipath/paths-linux.md).

## Plan

Publish what failover left crate-private, in the shapes the maintainer
settled on 2026-12-09 and 2026-12-12 (below), with nothing else changing
behavior:

- `pub mod path`: `Id` (with `index` and `Display`), `Status`, `Local`
  (deriving `Ord`), `Open`, `State`, `Reason`, `Event`, and `Error`. One
  `#[non_exhaustive]` `path::Error`, its connection-closed variant
  `ConnectionLost`; a `#[non_exhaustive]` `path::Open` built with
  `Open::new(local, remote)`, its `status` defaulting to Available and
  writable; and `Reason::Remote(TransportErrorCode)`. `Transmit`, `Open`,
  `Error`, `Reason`, and `Event` are `#[non_exhaustive]`; `State`, `Status`,
  `Id`, and `Local` are not, as a new lifecycle phase must break drivers'
  and FFI's builds. Path IDs from the API convert at the boundary, so none
  aliases path 0.
- `transport::Config::max_paths: Option<NonZeroU8>`, its doc keeping the
  advice failover added: no slot is kept spare, so a caller that wants to
  open a replacement while an abandoned path drains sets 3 or more.
- `Connection::{open_path, set_path_status, abandon_path, path_state, paths,
  max_paths, poll_path_event, path_stats}`, with
  `max_paths() -> Option<NonZeroU8>`, and `Stats::path`'s doc linking
  `Connection::path_stats`, so `cargo doc -D warnings` passes.
- `Transmit` gains `pub local: Option<path::Local>` and `#[non_exhaustive]`,
  with no constructor. The handle is an `Option` because stateless replies,
  one-path connections, path 0, and paths the server accepted have no local
  end the caller assigned.
- `kuic_sock::udp::Transmit` (decided 2026-12-28, moved here from `paths-linux.md`
  so `paths-linux.md` stays 100% additive in `0.23.x`) gains
  `pub interface_index: Option<u32>` (matching `RecvMeta::interface_index`,
  wired to `IP_PKTINFO` / `IPV6_PKTINFO` or defaulted to `None` in existing
  callers) and `#[non_exhaustive]`. The PR's title takes a `!`, and its Impact
  section says how drivers migrate both `kuic::Transmit` and
  `kuic_sock::udp::Transmit`, for the breaking cut's `MIGRATE.md` audit.
- `FrameStats` gains `path_abandon`, `path_status`, `max_path_id`,
  `paths_blocked`, and `path_cids_blocked`, copied in `Conn::stats()` from
  the many-path route's `PathFrameStats` (`ManyState::frame_tx` and
  `frame_rx`), so only the many-path route stores them. Measure the one-path
  layout before and after (`one_path_layout` and `connection_size`).
- Delete the private `_multipath` feature (its entry in
  `rs/kuic/Cargo.toml`, kuic's own dev-dependency features, `rs/Cargo.nix`,
  and the `max_paths` doc and `rs/justfile` comment that name it) with
  `fuzz::set_max_paths`, `fuzz::max_paths`, `fuzz::open_path`, and
  `fuzz::live_paths`, so the benches use the public field,
  `Connection::max_paths`, and the public path methods, and the test-only
  accessors the public
  methods replace (`Connection::set_path_status` and `path_frame_stats`
  under `cfg(any(test, feature = "_fuzz"))`).

Decided 2026-12-12 (maintainer, on
[moq-dev/moq#11395](https://github.com/moq-dev/moq/pull/11395)):

- ✅ **Failover and the public API land as two PRs**: failover now, in the
  additive phase, with kuic's public API unchanged so `just api-diff --deny`
  passes, and this quest once the breaking phase opens (rejected: one PR
  held for the breaking phase).
- ✅ The API keeps the 2026-12-09 shape above: one `path::Error` with
  `ConnectionLost`, `Open::new`, `Reason::Remote(TransportErrorCode)`,
  `max_paths() -> Option<NonZeroU8>`, `Ord` on `Local`, `#[non_exhaustive]`
  on `Transmit`, `Open`, `Error`, `Reason`, and `Event` but not on `State`,
  `Status`, `Id`, or `Local`, and `Transmit::local`.
- ✅ No hidden spare path ID: `open_path` returns `Limit` when every slot is
  held, and `max_paths`'s doc says to set 3 or more (rejected: reserving a
  slot, which breaks the limit's memory and `initial_max_path_id` contract
  and a limit of two).
- ✅ The five RFC 10069 frame counters stay in the many-path route's
  `PathFrameStats` and are copied into the public `FrameStats` at
  `Conn::stats()` time, zeros on a one-path connection (rejected: storing
  them in `FrameStats` itself, which grows every connection by 80 B).

Verify: `just api-diff` lists the additions and `kuic::Transmit` / `kuic_sock::udp::Transmit`'s breaks alone;
`cargo doc -D warnings`; both kuic suites, plain and through
`just rs kuic-many`; `just test interop --all`; and `just bench-kuic count`
against the merge-base, explaining every row that rose.

## Related

- [Paths on Linux](/quest/0.23.x/quic-multipath/paths-linux.md) - builds on the public path API and `Transmit::local`
