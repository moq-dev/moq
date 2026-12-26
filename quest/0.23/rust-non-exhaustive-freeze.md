# [M] Mark remaining evolving Rust public enums and structs #[non_exhaustive]

## Goal

Eliminate semver-freeze traps across all published Rust library crates in `0.23` (`phase = "breaking"`) by marking every evolving public `enum` and public-field `struct` as `#[non_exhaustive]` (adding constructors where struct literals were previously the only construction path), and enforce a ratchet so future public additions cannot silently introduce exhaustive enums or config/info/event structs.

Non-goals:
- Re-covering `kuic::Transmit` (already tracked in [Multipath path API](/quest/0.23/quic-multipath/path-api.md)) or `kixel_net::route::node::Attr` (already tracked in [moq-lite-08 and Kixel defaults](/quest/0.23/kixel-net/lite-08-and-defaults.md)).
- Touching `moq-ffi` UniFFI bridge records/enums, `fuzz`/`sim`/`test-support`-only types, or intentionally fixed-arity binary/POD types (such as `kuic::Side`, `hang::catalog::Orientation`, `hang::catalog::Display`, `kuic_sock::udp::EcnCodepoint`, `moq_video::Size`).
- Narrowing root `pub use *` globs or module visibility (tracked in [Narrow public crate roots](/quest/0.23/narrow-rust-crate-roots.md)).

## Plan

### Verified exhaustive public types on `main`

1. **`hang`** (`0.22.x` minor line):
   - `rs/hang/src/health.rs:15,30,149,249,259`: `Verdict`, `Role`, `Reset`, `Input` enums and `Limits<T>` struct lack `#[non_exhaustive]` even though every other struct in `health.rs` (`Observer`, `Report`, `Sample`, `Thresholds`, `TransportThresholds`, `PublisherThresholds`, `ViewerThresholds`, `Evidence`, `Connection`, `Rendition`, `Health`) carries `#[non_exhaustive]`. Adding a new health metric `Input` (e.g. `Jitter`, `Bitrate`) or `Reset` reason is currently a breaking change.
   - `rs/hang/src/container/frame.rs:53`: `Frame { pub timestamp, pub payload }` lacks `#[non_exhaustive]` (see `## Waiting` regarding keeping POD vs constructor).
2. **`kixel-net`** (`0.1.x` off-minor exemption in `version.json`; requires its own minor bump):
   - Always-public (non-`_kixel`) error/routing/transport types missing `#[non_exhaustive]`:
     - `rs/kixel-net/src/goaway.rs:24,225`: `goaway::Error`, `goaway::Draining` (already has `Draining::new`).
     - `rs/kixel-net/src/route/mod.rs:195`: `route::Error`.
     - `rs/kixel-net/src/route/node.rs:48,145,175,197,235`: `Filing`, `Output`, `Gone`, `Via`, `Leg` (alongside `Attr` in `lite-08-and-defaults.md`).
     - `rs/kixel-net/src/route/relay.rs:127,145,161,219,323,655,668,711,807,820,1285`: `NodeName`, `Hop`, `Offer`, `Here`, `Claim`, `Change`, `Edit`, `Msg`, `Role`, `Port`, `Kept`.
     - `rs/kixel-net/src/transport.rs:16,867,902`: `Address`, `SendOptions`, `Ungrouped`.
   - Also check `_kixel`-gated `link::TransportError` (`rs/kixel-net/src/link/transport.rs:40`) and `link::Verdict` (`rs/kixel-net/src/link/error.rs:188`) if graduated out of `_kixel` in `0.23`.
3. **`moq-net`** (`0.22.x`):
   - `rs/moq-net/src/setup.rs:130`: `setup::Token { pub kind, pub value }` (see `## Waiting`).
4. **`kuic` and `kuic-sock`** (`0.1.x` `kuic` group in `version.json`; requires `just version --group kuic` bump):
   - `rs/kuic/src/endpoint.rs:2003,2133`: `AcceptError` (pub fields `cause`, `response`), `RetryError`.
   - `rs/kuic-sock/src/shard.rs:302,516`: `Steer` enum, `Handoff` struct.
   - `rs/kuic-sock/src/udp/mod.rs:133`: `udp::Transmit` struct (distinct from `kuic::Transmit`).
5. **`moq-tokio` and `moq-uring`** (`0.22.x`):
   - `rs/moq-tokio/src/failover.rs:37`: `Attempt<E>`.
   - `rs/moq-tokio/src/listen.rs:260`: `PreHandshake` config struct.
   - `rs/moq-tokio/src/quic/driver/send.rs:592`: `send::Options<'a>`.
   - `rs/moq-tokio/src/source.rs:119`: `Full` error enum (if kept public after `_relay` retirement).
   - `rs/moq-uring/src/udp.rs:484`: `Bound` enum (also missing `Debug`).
6. **`moq-relay`** (`0.22.x`):
   - `rs/moq-relay/src/runtime.rs:66`: `Workers` config enum.
   - `rs/moq-relay/src/auth.rs:1384`: `Admission` struct.
   - `rs/moq-relay/src/cluster.rs:65` (`Cluster`) and `rs/moq-relay/src/shutdown.rs:193` (`Observer`): confirm whether kept public after [narrow-rust-crate-roots.md](/quest/0.23/narrow-rust-crate-roots.md).
7. **`moq-mux`, `moq-video`, `qmux`, `moq-hls`**:
   - `rs/moq-mux/src/rate.rs:101` (`Target`), `rs/moq-mux/src/sync.rs:46` (`Delay`), `rs/moq-mux/src/codec/{aac/adts.rs:54, mp3.rs:43, opus/mapping.rs:21}` (`Header`/`Config`).
   - `rs/moq-video/src/capture/portal.rs:17` (`Kind`), `rs/moq-video/src/render/export.rs:77` (`Route`), `rs/moq-video/src/color.rs:36` (`Color`).
   - `rs/qmux/src/socket.rs:63` (`SocketBytes`, off-minor `0.8.x` exemption).
   - `rs/moq-hls/src/error.rs:5` (`SequenceKind`, skip if [delete-hls-dash.md](/quest/0.23/delete-hls-dash.md) lands first).

### Implementation steps

1. Add `#[non_exhaustive]` to every evolving public enum and public-field struct listed above (skipping any item demoted to `pub(crate)` by [narrow-rust-crate-roots.md](/quest/0.23/narrow-rust-crate-roots.md) or deleted by [delete-hls-dash.md](/quest/0.23/delete-hls-dash.md)).
2. For every public-field struct that becomes `#[non_exhaustive]` and lacks a constructor (such as `hang::health::Limits::new`, `moq_tokio::listen::PreHandshake` via `Default`, `kuic_sock::udp::Transmit::new`, `moq_mux::codec::mp3::Config::new`, etc.), add ergonomic `new(...)` / `Default` constructors and update workspace call sites.
3. Add a `#[non_exhaustive]` verification check (either via `sh/api-diff/` rustdoc JSON inspection or workspace clippy `exhaustive_enums` / `exhaustive_structs` with an explicit documented allowlist for fixed-arity POD/binary types) so future additive phases cannot introduce unintentional exhaustive public types.
4. Update `MIGRATE.md` for each affected crate, note off-minor version bumps (`kixel-net`, `kuic` group, `qmux`), mark the PR `!`, and run `just check` and `just api-diff`.

Public API: breaking in `0.23` across `hang`, `moq-net`, `moq-tokio`, `moq-uring`, `moq-relay`, `moq-mux`, `moq-video` (and off-minor bumps for `kixel-net`, `kuic`/`kuic-sock`, `qmux`): adds `#[non_exhaustive]` and constructors. Wire: none.

## Waiting

- Maintainer: Should compact 2-field value types `hang::container::Frame` (`timestamp`, `payload`) and `moq_net::setup::Token` (`kind`, `value`) also become `#[non_exhaustive]` with `::new(...)` constructors, or stay struct-literal PODs?
  1. Mark #[non_exhaustive] with constructors (Recommended) - mark both `#[non_exhaustive]` with `Frame::new(timestamp, payload)` and `Token::new(kind, value)` / `Token::out_of_band(value)` constructors so additive fields never require another breaking bump.
  2. Keep as exhaustive POD structs - keep `Frame` and `Token` as exhaustive struct-literal PODs and add them to the fixed-arity allowlist.

- Maintainer: How should the CI ratchet enforce `#[non_exhaustive]` on new public types?
  1. Rustdoc-JSON check in sh/api-diff/ (Recommended) - add a rustdoc-JSON check in `sh/api-diff/` (reusing the JSON already generated by `api-diff`) with a small per-crate allowlist for fixed-arity types like `Side`, `Orientation`, `Display`, and `Size`.
  2. Clippy exhaustive lints - enable `clippy::exhaustive_enums` and `clippy::exhaustive_structs` per published crate with `#[expect(...)]` annotations on allowed POD types.
  3. Manual audit only - rely on manual review during [Audit additive API changes](/quest/0.23/audit-api.md) without an automated ratchet.

## Related

- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - narrows which modules/types remain public in `0.23`
- [Multipath path API](/quest/0.23/quic-multipath/path-api.md) - adds `#[non_exhaustive]` to `kuic::Transmit`
- [moq-lite-08 and Kixel defaults](/quest/0.23/kixel-net/lite-08-and-defaults.md) - adds `#[non_exhaustive]` to `kixel_net::route::node::Attr`
- [Delete HLS and DASH](/quest/0.23/delete-hls-dash.md) - may remove `moq-hls` in `0.23`
- [Audit additive API changes for better breaking shapes](/quest/0.23/audit-api.md) - companion `0.23` API audit
