# [S] Forward async feature across 0.22.x crates, empty moq-watch defaults, and add Addr FromStr

## Goal

Fix `async` feature forwarding across `0.22.x` published Rust crates (`hang`, `moq-json`, `moq-stats`, `moq-mux`) so external standalone crates enabling `--features async` compile cleanly without workspace feature unification, empty `default = []` on unpublished `moq-watch` (`0.0.1`) before its first crates.io release, add `FromStr` for `moq_tokio::connect::Addr` and `moq_tokio::Addrs`, and verify single-crate consumer feature combinations without dev-dependency leakage.

Non-goals: re-exporting third-party `url::Url` or `bytes::Bytes` at crate roots (keeps crate roots lean and aligned with [narrow-rust-crate-roots](/quest/0.23/narrow-rust-crate-roots.md)); dropping the `async` feature completely (owned by [drop-no-async-feature](/quest/0.23/drop-no-async-feature.md) in `0.23`); or emptying default features on already-published `moq-video` and `moq-transcode` (owned by [empty-media-default-features](/quest/0.23/empty-media-default-features.md) in `0.23`).

## Plan

Decided 2026-12-26:
- Empty `default = []` on unpublished `moq-watch` (`0.0.1`, absent from `origin/release`) now in `0.22.x` and update `sh/rs/media-features.sh:127-130` and `sh/rs/select.test.py:1407-1410` to forbid `kodecs-nvenc` by default, so `moq-watch` never publishes hardware-decoder defaults to crates.io.
- Implement `FromStr` on `moq_tokio::connect::Addr` and `moq_tokio::Addrs` (with `moq_tokio::connect::Error`) only; do not add third-party `url::Url` or `bytes::Bytes` re-exports at crate roots (aligned with [narrow-rust-crate-roots](/quest/0.23/narrow-rust-crate-roots.md)).

Verified state on `main` (`0a97e9936f`):

1. **Incomplete `async` feature forwarding in `0.22.x` crates**:
   - `rs/hang/Cargo.toml:20`: `async = ["kio/async"]` does not forward `moq-net/async` or `moq-json/async`.
   - `rs/moq-json/Cargo.toml:20`: `async = ["kio/async"]` does not forward `moq-net/async`.
   - `rs/moq-stats/Cargo.toml:20`: `async = ["kio/async"]` does not forward `moq-net/async` or `moq-json/async`.
   - `rs/moq-mux/Cargo.toml:20`: `async = ["kio/async", "moq-net/async"]` forwards `moq-net/async`, but not `hang/async` or `moq-json/async` (forcing `rs/moq-mux/Cargo.toml:55-60` `[dev-dependencies]` to turn both on manually).
   - Deliberately excluded: `moq-auth` (`rs/moq-auth/Cargo.toml:17,22`), whose default `client` feature enables `async` and whose non-test code uses only `moq-net` path/prefix/loopback types; forwarding `moq-net/async` there would pull Lite/IETF sessions, `futures-util`, and `slab` into every default `moq-auth` build for no gain.
   - Inside this workspace, `moq-tokio` and `[dev-dependencies]` unify `async` across all crates, hiding the snag. An external Cargo project depending on `hang = { version = "0.22", features = ["async"] }`, `moq-json = { version = "0.22", features = ["async"] }`, or `moq-mux = { version = "0.22", features = ["async"] }` without `moq-tokio` hits missing `.await` methods on the `moq_net` / `hang` / `moq_json` handles those crates return.
   - `sh/rs/net-features.sh` checks only `kio`, `kixel-net`, and `moq-net`, never these downstream library crates.
2. **`moq-watch` hardware codec default features missed before first publish**:
   - `rs/moq-watch/Cargo.toml:20` sets `default = ["mediacodec", "nvidia", "v4l2", "vaapi"]`, even though root `Cargo.toml:151` already disables defaults on `moq-watch` alongside `moq-video` and `moq-transcode`.
   - [empty-media-default-features](/quest/0.23/empty-media-default-features.md) covers only `moq-video` and `moq-transcode`. Because `moq-watch` is `0.0.1` and not yet published on `origin/release`, setting `default = []` now avoids ever shipping hardware codec defaults on crates.io and passes `just api-diff --deny`.
3. **URL string parsing boilerplate for minimal standalone Rust apps**:
   - `moq_tokio::Client::connect` (`rs/moq-tokio/src/client.rs:498`) takes `impl Into<Addrs>`, where `Addr` and `Addrs` implement `From<url::Url>` (`rs/moq-tokio/src/connect.rs:98,282,288`) but neither implements `FromStr`. Every standalone consumer must add `url = "2"` to `Cargo.toml` just to dial a URL string.

Implementation steps:

1. **Forward `async` consistently in `0.22.x` crates**:
   - `rs/hang/Cargo.toml`: `async = ["kio/async", "moq-net/async", "moq-json/async"]`
   - `rs/moq-json/Cargo.toml`: `async = ["kio/async", "moq-net/async"]`
   - `rs/moq-stats/Cargo.toml`: `async = ["kio/async", "moq-net/async", "moq-json/async"]`
   - `rs/moq-mux/Cargo.toml`: `async = ["kio/async", "moq-net/async", "hang/async", "moq-json/async"]` (and drop the now-redundant `[dev-dependencies]` feature overrides on `hang` and `moq-json` if clean).
   - Confirm `--no-default-features` (`rs::no-async`) stays unchanged and green.
2. **Set `default = []` on unpublished `rs/moq-watch/Cargo.toml`**:
   - Empty `default = []` in `rs/moq-watch/Cargo.toml:20`, update its feature comment and crate doc (`rs/moq-watch/src/lib.rs:20-23`), verify every workspace consumer (`moq-cli`, `moq-ffi`, tests, benches) explicitly lists the decoder features it intends, and update `sh/rs/media-features.sh:127-130` and `sh/rs/select.test.py:1407-1410` so the `moq-watch defaults` assertion forbids `kodecs-nvenc` instead of requiring it.
3. **Add `FromStr` for `moq_tokio::connect::Addr` and `moq_tokio::Addrs`**:
   - Implement `std::str::FromStr` with `type Err = moq_tokio::connect::Error` (keeping `url::ParseError` out of the error signature) on `Addr` and `Addrs` in `rs/moq-tokio/src/connect.rs`, so callers can parse `"https://relay.example.com/anon".parse::<moq_tokio::Addrs>()?` without adding a direct `url` dependency.
4. **Verify**:
   - Add a fast library-only `--lib` check (no dev-dependency unification) verifying `hang`, `moq-json`, `moq-mux`, `moq-stats`, and `moq-watch` build cleanly both with `--no-default-features` and with `--no-default-features --features async` (where defined).
   - Regenerate `Cargo.lock` / `workspace-hack` if needed, run `just api-diff --deny --changed=origin/main rust`, `just rs media-features --all`, and `just check`.

Public API: additive (`FromStr` on `moq_tokio::connect::Addr` / `Addrs`, `default = []` on unpublished `0.0.1` `moq-watch`, and `async` feature forwarding in `0.22.x`). Wire: none.

## Related

- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - `0.23` counterpart for already-published `moq-video` and `moq-transcode`
- [Make async unconditional and drop the no-async feature matrix](/quest/0.23/drop-no-async-feature.md) - removes `async` features in `0.23`
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - curates root re-exports in `0.23`
