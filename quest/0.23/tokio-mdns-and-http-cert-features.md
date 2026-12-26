# [S] Feature-gate mdns-sd and reqwest in moq-tokio

## Goal

Gate LAN mDNS discovery (`mdns-sd` behind feature `mdns`) and insecure `http://` dev certificate fingerprint fetching (`reqwest` behind feature `http-cert`) in `rs/moq-tokio/Cargo.toml` in `0.23` (`phase = "breaking"`), keeping both enabled in `default` (and enabled where workspace crates actively use them: `mdns` in `moq-relay` for `[cluster.lan]`, and `http-cert` in `moq-cli`, `moq-relay`, `moq-ffi`, and `moq-interop`) so `default-features = false` consumers that never invoke them (`moq-ffi` dropping `mdns`, and production/headless embedders like `moq-dev/studio` and `moq-dev/obs`'s `moq-ingest` dropping both `mdns` and `http-cert`) no longer pull `mdns-sd` or `reqwest`.

Non-goals: trimming `tokio = { features = ["full"] }` (already owned in `0.22.0` by [Trim tokio full and replace futures meta-crate](/quest/0.22.0/dep-trim/async-feature-trim.md)); upgrading `mdns-sd` to `0.23` and removing `impl From<mdns_sd::Error>` (owned by [Upgrade mdns-sd to 0.23 and hide mdns_sd::Error](/quest/0.23/mdns-sd-023-hide-error.md)); dropping `mdns` from default `moq-relay` (`[cluster.lan]`) or dropping `http-cert` from prebuilt `moq-ffi` / `moq-relay` / `moq-cli` builds; or changing runtime behavior when `mdns` and `http-cert` are enabled.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ combine [moq-dev/moq#14036](https://github.com/moq-dev/moq/issues/14036) and [moq-dev/moq#14050](https://github.com/moq-dev/moq/issues/14050) in `0.23` (`phase = "breaking"`) because `rs/moq-tokio/Cargo.toml:18` already documents `default-features = false` consumers, so moving `pub mod mdns` and `http://` fingerprint fetching behind optional features is a breaking change for `default-features = false` callers (`tokio` `"full"` in `#14050` is already handled in `0.22.0` by `async-feature-trim.md`).

Verified state on `main`:
- `rs/moq-tokio/Cargo.toml:18,71,78`: `default = ["env-filter", "toml", "watch"]`, while `mdns-sd` and `reqwest` are unconditional dependencies (root `Cargo.toml:166` sets `default-features = false` on `moq-tokio`).
- `rs/moq-tokio/src/lib.rs:44` exposes `pub mod mdns;` (`rs/moq-tokio/src/mdns.rs` is the sole user of `mdns-sd`). Within this workspace, `rs/moq-relay/src/cluster/{config,dial,sources}.rs` actively uses `moq_tokio::mdns` for `[cluster.lan]` / `moq --cluster-lan`; other workspace crates (`moq-ffi`, `libmoq`, `moq-rtsp`, `moq-srt`, `moq-webrtc`, `moq-gst`, `moq-boy`) do not.
- `rs/moq-tokio/src/quic/backend.rs:39-79,772-795`: `fetch_fingerprint` is the sole user of `reqwest`, invoked only for `http://` dev certificate fingerprint bootstrap. Within this workspace, `moq-ffi` (`test/interop/interop.sh:1019`, `demo/carla/sim/moq_carla_sim/main.py:38`, and prebuilt SDK clients dialing local `http://localhost:4443` dev relays), `moq-relay` (`test/drain/run.sh:99` `--cluster-connect http://...`), `moq-cli`, and `moq-interop` actively use `http://` dials.

Steps:

1. In `rs/moq-tokio/Cargo.toml`:
   - Make `mdns-sd` optional behind `mdns = ["dep:mdns-sd"]` and `reqwest` optional behind `http-cert = ["dep:reqwest"]`.
   - Update `default = ["env-filter", "http-cert", "mdns", "toml", "watch"]` and keep `[package.metadata.docs.rs]` documenting all public features.
2. In `rs/moq-tokio/src/`:
   - Gate `pub mod mdns;` (`rs/moq-tokio/src/lib.rs:44`) on `#[cfg(feature = "mdns")]` (and gate mDNS-only tests accordingly).
   - Gate `fetch_fingerprint` (`rs/moq-tokio/src/quic/backend.rs:39-79`) on `#[cfg(feature = "http-cert")]`; when `not(feature = "http-cert")`, attempting an `http://` fingerprint bootstrap returns a clear `Error::FetchFingerprint` explaining the `http-cert` feature is disabled.
3. Audit workspace `moq-tokio` dependents:
   - Keep `mdns` enabled in `rs/moq-relay/Cargo.toml` (for `[cluster.lan]`, leaving any optional `moq-relay` LAN feature gate to `relay-embedded-features.md` if desired) and leave `mdns` off for non-LAN crates (`moq-ffi`, `libmoq`, `moq-rtsp`, `moq-srt`, `moq-webrtc`, `moq-gst`, `moq-boy`, `moq-bench`).
   - Keep `http-cert` enabled in `rs/moq-ffi/Cargo.toml`, `rs/moq-relay/Cargo.toml`, `rs/moq-cli/Cargo.toml`, `rs/libmoq/Cargo.toml`, `rs/moq-gst/Cargo.toml`, `rs/moq-boy/Cargo.toml`, `rs/moq-bench/Cargo.toml`, and `rs/moq-interop/Cargo.toml` so local dev `http://` dials, CARLA, drain tests, and `just test interop --all` stay green; leave `http-cert` off on crates that never dial `http://` (`moq-rtsp`, `moq-srt`, `moq-webrtc`), while downstream embedders (`moq-dev/studio`, `moq-dev/obs`'s `moq-ingest`) opt out via `default-features = false`.
4. Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`. Confirm `cargo tree -p moq-tokio --no-default-features -e normal` drops `mdns-sd`, `flume`, `if-addrs`, `socket-pktinfo`, `fastrand`, `spin`, and `reqwest`, and confirm `cargo tree -p moq-ffi -e normal` drops `mdns-sd` while keeping `http-cert` (`just test interop --all`), reporting before/after crate counts in the PR body.
5. Document the breaking `default-features = false` feature split in `rs/moq-tokio/MIGRATE.md`, mark the PR title with `!`, and run `just rs features`, `just api-diff`, `just test interop --all`, and `just ci`.

Public API: breaking (gates `moq_tokio::mdns` behind feature `mdns` and `http://` dev certificate fingerprint fetch behind feature `http-cert` for `default-features = false` callers in `0.23`). Wire: none.

## Closes

- [#14036](https://github.com/moq-dev/moq/issues/14036)
- [#14050](https://github.com/moq-dev/moq/issues/14050)

## Related

- [Trim tokio full and replace futures meta-crate with direct crates](/quest/0.22.0/dep-trim/async-feature-trim.md) - handles the `tokio = ["full"]` trim from `#14050` in `0.22.0`
- [Upgrade mdns-sd to 0.23 and hide mdns_sd::Error from moq_tokio::mdns::Error](/quest/0.23/mdns-sd-023-hide-error.md) - sibling `0.23` `mdns-sd` cleanup
- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - sibling `0.23` feature-default cleanup
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - sibling `0.23` `moq-tokio` API cleanup
- [Feature-gate embedded-unused HTTP, metrics, io_uring, and TOML stacks in moq-relay](/quest/0.23/relay-embedded-features.md) - `moq-relay` keeps `mdns` and `http-cert` by default; optional embedded relay LAN opt-out can coordinate there
