# [S] Feature-gate mdns-sd and reqwest in moq-tokio, bump mdns-sd to 0.23, and hide mdns_sd::Error

## Goal

In one cohesive `0.23.0` `moq-tokio` PR:

1. Gate LAN mDNS discovery (`mdns-sd` behind feature `mdns`) and insecure `http://` dev certificate fingerprint fetching (`reqwest` behind feature `http-cert`) in `rs/moq-tokio/Cargo.toml` (keeping both in `default` while enabling only what each workspace crate uses so `default-features = false` embedders such as `moq-ffi` drop `mdns-sd`, and headless embedders drop both `mdns-sd` and `reqwest`).
2. Upgrade workspace `mdns-sd` from `0.22` to `0.23` (picking up subtype-query and stale-reply fixes), remove the `mdns-sd >=0.23` ignore in `.github/dependabot.yml`, and delete `impl From<mdns_sd::Error> for moq_tokio::mdns::Error` so future `mdns-sd` 0.x bumps never break `moq-tokio`'s public semver again.

Non-goals: trimming `tokio` features (done in `0.22.0`); dropping `mdns` from default `moq-relay` (`[cluster.lan]`) or dropping `http-cert` from prebuilt `moq-ffi` / `moq-relay` / `moq-cli` builds; or changing runtime behavior when `mdns` and `http-cert` are enabled.

## Plan

Decided 2026-12-25 (`#14036`, `#14050`) and 2026-12-28 (`0.23` audit & roadmap plan): ✅ consolidate `tokio-mdns-and-http-cert-features` (`#14036`, `#14050`) and `mdns-sd-023-hide-error` (`#12068`) into one `moq-tokio` breaking PR (touching the exact same `Cargo.toml`, `mdns.rs`, `Cargo.nix`, and `workspace-hack` files once).

Steps:

1. **Upgrade `mdns-sd` to `0.23` and hide `mdns_sd::Error` (`Cargo.toml`, `.github/dependabot.yml`, `rs/moq-tokio/src/mdns.rs`)**:
   - Bump `mdns-sd` from `"0.22"` to `"0.23"` in root `Cargo.toml` and remove the `mdns-sd >=0.23` ignore in `.github/dependabot.yml`.
   - Remove `impl From<mdns_sd::Error> for moq_tokio::mdns::Error` in `rs/moq-tokio/src/mdns.rs`, keeping `ErrorKind::Mdns` private and converting internal `mdns_sd::Error` values explicitly inside `mdns.rs`.
   - Verify same-app discovery, isolation from other subtypes, and withdrawal in `moq-tokio`'s mDNS tests.
2. **Feature-gate `mdns-sd` and `reqwest` in `rs/moq-tokio/Cargo.toml`**:
   - Make `mdns-sd` optional behind `mdns = ["dep:mdns-sd"]` and `reqwest` optional behind `http-cert = ["dep:reqwest"]`.
   - Update `default = ["env-filter", "http-cert", "mdns", "toml", "watch"]` and keep `[package.metadata.docs.rs]` documenting all public features.
   - Gate `pub mod mdns;` on `#[cfg(feature = "mdns")]` (and gate mDNS-only tests accordingly).
   - Gate `fetch_fingerprint` (`rs/moq-tokio/src/quic/backend.rs`) on `#[cfg(feature = "http-cert")]`; when disabled, attempting an `http://` fingerprint bootstrap returns a clear `Error::FetchFingerprint` naming the disabled `http-cert` feature.
3. **Audit workspace `moq-tokio` dependents**:
   - Enable `mdns` only in `rs/moq-relay/Cargo.toml` (leaving `mdns` off for `moq-ffi`, `libmoq`, `moq-srt`, `moq-webrtc`, `moq-gst`, `moq-boy`, `moq-bench`).
   - Keep `http-cert` enabled in `moq-ffi`, `moq-relay`, `moq-cli`, `libmoq`, `moq-gst`, `moq-boy`, `moq-bench`, and `moq-interop`; leave `http-cert` off on crates that never dial `http://` (`moq-srt`, `moq-webrtc`).
4. **Regenerate and verify**:
   - Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`. Confirm `cargo tree -p moq-tokio --no-default-features -e normal` drops `mdns-sd`, `flume`, `if-addrs`, `socket-pktinfo`, `fastrand`, `spin`, and `reqwest`, and confirm `cargo tree -p moq-ffi -e normal` drops `mdns-sd` while keeping `http-cert`.
   - Mark the PR title with `!`, document the `default-features = false` feature split and removal of `From<mdns_sd::Error>` under `## Impact` for `MIGRATE.md`, and run `just rs features`, `just api-diff`, `just test interop --all`, and `just ci`.

Public API: breaking in `moq-tokio` (gates `moq_tokio::mdns` behind `mdns` and `http://` fingerprint fetch behind `http-cert` for `default-features = false` callers, and removes `impl From<mdns_sd::Error> for moq_tokio::mdns::Error`). Wire: none.

## Closes

- [#12068](https://github.com/moq-dev/moq/issues/12068)
- [#14036](https://github.com/moq-dev/moq/issues/14036)
- [#14050](https://github.com/moq-dev/moq/issues/14050)

## Related

- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - sibling `0.23` feature-default cleanup
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - sibling `0.23` `moq-tokio` API cleanup
- [Feature-gate embedded-unused HTTP, metrics, io_uring, and TOML stacks in moq-relay](/quest/0.23/relay-embedded-features.md) - `moq-relay` embedded feature gates
