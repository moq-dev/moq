# [S] Forward async feature across 0.22.x crates, empty moq-watch defaults, and improve Rust consumer ergonomics

## Goal

Fix `async` feature forwarding across `0.22.x` published Rust crates (`hang`, `moq-json`, `moq-stats`, `moq-mux`) so external standalone crates enabling `--features async` compile cleanly without workspace feature unification, empty `default = []` on unpublished `moq-watch` (`0.0.1`) before its first crates.io release (pending `## Waiting`), add `FromStr` for `moq_tokio::connect::Addr` and `moq_tokio::Addrs`, and verify single-crate consumer feature combinations without dev-dependency leakage.

Non-goals: dropping the `async` feature completely (owned by [drop-no-async-feature](/quest/0.23/drop-no-async-feature.md) in `0.23`); emptying default features on already-published `moq-video` and `moq-transcode` (owned by [empty-media-default-features](/quest/0.23/empty-media-default-features.md) in `0.23`); or narrowing crate roots (owned by [narrow-rust-crate-roots](/quest/0.23/narrow-rust-crate-roots.md) in `0.23`).

## Plan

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
3. **Transitive `url::Url` / `bytes::Bytes` boilerplate for minimal standalone Rust apps**:
   - `moq_tokio::Client::connect` (`rs/moq-tokio/src/client.rs:498`) takes `impl Into<Addrs>`, where `Addr` and `Addrs` implement `From<url::Url>` (`rs/moq-tokio/src/connect.rs:98,282,288`) but neither implements `FromStr`, and `moq-tokio` does not re-export `url::Url`. Every standalone consumer must add `url = "2"` to `Cargo.toml` just to dial a URL string.
   - `moq_net::frame::Frame.payload` (`rs/moq-net/src/model/frame.rs:89`) exposes `bytes::Bytes`, while `moq-net` re-exports `IntoBytes` (`rs/moq-net/src/model/bytes.rs`) without `Bytes`, forcing consumers that name the payload type to keep `bytes = "1"` in lockstep in `Cargo.toml`.

Implementation steps:

1. **Forward `async` consistently in `0.22.x` crates**:
   - `rs/hang/Cargo.toml`: `async = ["kio/async", "moq-net/async", "moq-json/async"]`
   - `rs/moq-json/Cargo.toml`: `async = ["kio/async", "moq-net/async"]`
   - `rs/moq-stats/Cargo.toml`: `async = ["kio/async", "moq-net/async", "moq-json/async"]`
   - `rs/moq-mux/Cargo.toml`: `async = ["kio/async", "moq-net/async", "hang/async", "moq-json/async"]` (and drop the now-redundant `[dev-dependencies]` feature overrides on `hang` and `moq-json` if clean).
   - Confirm `--no-default-features` (`rs::no-async`) stays unchanged and green.
2. **Set `default = []` on unpublished `rs/moq-watch/Cargo.toml`** (pending `## Waiting`):
   - Under the recommended option: empty `default = []` in `rs/moq-watch/Cargo.toml:20`, update its feature comment and crate doc (`rs/moq-watch/src/lib.rs:20-23`), verify every workspace consumer (`moq-cli`, `moq-ffi`, tests, benches) explicitly lists the decoder features it intends, and update `sh/rs/media-features.sh:127-130` and `sh/rs/select.test.py:1407-1410` so the `moq-watch defaults` assertion forbids `kodecs-nvenc` instead of requiring it.
3. **Add `FromStr` for `moq_tokio::connect::Addr` and `moq_tokio::Addrs`** (and apply the `## Waiting` decision on vocabulary re-exports):
   - Implement `std::str::FromStr` (`type Err = url::ParseError;` or a thin `connect::Error` wrapper; keep `url` out of error types if `url` is not re-exported, or use `url::ParseError` if `url::Url` is re-exported; see `## Waiting`) on `Addr` and `Addrs` in `rs/moq-tokio/src/connect.rs`, so callers can parse `"https://relay.example.com/anon".parse::<moq_tokio::Addrs>()?`.
4. **Verify**:
   - Add a fast library-only `--lib` check (no dev-dependency unification) verifying `hang`, `moq-json`, `moq-mux`, `moq-stats`, and `moq-watch` build cleanly both with `--no-default-features` and with `--no-default-features --features async` (where defined).
   - Regenerate `Cargo.lock` / `workspace-hack` if needed, run `just api-diff --deny --changed=origin/main rust`, `just rs media-features --all` (if `moq-watch` defaults changed), and `just check`.

Public API: additive (`FromStr` on `moq_tokio::connect::Addr` / `Addrs`, optional `Url` / `Bytes` re-exports and `default = []` on unpublished `0.0.1` `moq-watch` pending `## Waiting`, and `async` feature forwarding in `0.22.x`). Wire: none.

## Waiting

- Maintainer: should unpublished `moq-watch` (`0.0.1`, not on `origin/release`) empty `default = []` now in `0.22.x` or wait for `0.23` alongside `moq-video` and `moq-transcode`?
  - Empty `default = []` on `moq-watch` in `0.22.x` before its first crates.io release and flip `sh/rs/media-features.sh:127-130` / `sh/rs/select.test.py:1407-1410` to forbid `kodecs-nvenc` by default (Recommended) - avoids ever publishing hardware-decoder defaults on `moq-watch` while passing `api-diff --deny`
  - Keep `moq-watch` hardware defaults through `0.22.x` and add `moq-watch` to [empty-media-default-features](/quest/0.23/empty-media-default-features.md) in `0.23` - keeps `moq-watch`, `moq-video`, and `moq-transcode` consistent until `0.23`
- Maintainer: should `moq-tokio` re-export `url::Url` (or `url`) and `moq-net` re-export `bytes::Bytes` alongside `FromStr` on `Addr`/`Addrs`?
  - Implement `FromStr` on `Addr`/`Addrs` using an opaque parse error (`moq_tokio::connect::Error`), and re-export `bytes::Bytes` from `moq_net` + `url::Url` from `moq_tokio` (Recommended) - lets minimal Rust consumers depend only on `moq-net` + `moq-tokio` + `tokio` without adding transitive `url`/`bytes` dependencies to `Cargo.toml`
  - Implement `FromStr` on `Addr`/`Addrs` only, without adding third-party re-exports at crate roots - aligns strictly with [narrow-rust-crate-roots](/quest/0.23/narrow-rust-crate-roots.md) at the cost of requiring external apps to declare `url` and `bytes` directly

## Related

- [Make every Rust feature-matrix shard pass](/quest/0.22.0/fix-rs-features-matrix.md) - owns repairing existing `just rs features` matrix shards and `cargo hakari disable` checks
- [Make moq-tokio and moq-crypto TLS and dial errors actionable for Rust library consumers](/quest/0.22.0/rs-tokio-tls-and-connect-diagnostics.md) - companion Rust consumer-DX quest
- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - `0.23` counterpart for already-published `moq-video` and `moq-transcode`
- [Make async unconditional and drop the no-async feature matrix](/quest/0.23/drop-no-async-feature.md) - removes `async` features in `0.23`
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - curates root re-exports in `0.23`
