# [S] Fix remaining main Nightly failures

## Goal

Fix the remaining deterministic and seed-reproducible `main` Nightly failures (`moq-tokio` feature-off/Android clippy lint, `moq-net` private rustdoc link, Windows `moq-relay` absent-auth-server hint test, and `kuic` `simulcast_reopens_top_rung` seed) so `Nightly` reflects real regressions only.

## Plan

From Nightly run `52120015508` (`6772f8ea1c`). Placed in `0` per [quest/0/README.md](/quest/0/README.md) because `features`, `quic-sim`, and Windows `platform` are release-check members ([release checks](/quest/0.24/release-checks.md)):

- Already fixed or covered elsewhere (do not duplicate):
  - [moq-dev/moq#14599](https://github.com/moq-dev/moq/pull/14599) fixed `beyond_group`.
  - [moq-dev/moq#14525](https://github.com/moq-dev/moq/pull/14525) fixed HLS `long_gops`.
  - [moq-dev/moq#14604](https://github.com/moq-dev/moq/pull/14604) fixed macOS compact-unwind linking in `moq-cli`.
  - Open PR [moq-dev/moq#14512](https://github.com/moq-dev/moq/pull/14512) covers `competing_bbr`.
- Out of scope (runner ops, not a `moq` code change): the `Tests (sanitizers)` failure on `public-async-moq-dev` (`mbx gc`: `Permission denied (os error 13)`, same class as `#14580` / dotfiles `#706`) is tracked as self-hosted runner ops and must not be mixed into this code PR.

Fix the four remaining `moq` code failures:

1. **`moq-tokio` clippy `field_reassign_with_default`** (`rs/moq-tokio/src/log/test.rs:617-638`):
   Both `json_format_requires_the_feature` (`#[cfg(not(feature = "json"))]`) and `json_format_is_rejected_on_android` (`#[cfg(target_os = "android")]`) construct `let mut log = Log::default(); log.format = LogFormat::Json;`. Initialize `Log` with struct update syntax (`Log { format: LogFormat::Json, ..Log::default() }`) and verify clippy with `--no-default-features` / without `json`.
2. **`moq-net` private intra-doc link** (`rs/moq-net/src/reconnect/model.rs:10`):
   The module doc comment links ``[`Oracle`]``, which refers to private `struct Oracle` (`rs/moq-net/src/reconnect/model.rs:398`) and triggers `rustdoc::private_intra_doc_links` under `-D warnings`. Change the doc reference to plain code (`Oracle`) or expose what is intended, and verify `cargo doc` with `-D warnings` and the model feature enabled.
3. **Windows `moq-relay` absent-auth-server hint test** (`rs/moq-relay/src/auth/tests.rs:63-93`):
   `an_absent_auth_server_is_hinted_once` fails `assert_eq!(hints(), 1)` at line 92 on Windows. Check `rs/moq-relay/src/auth/packaged.rs:14,43-58` first: `PROBE` is `1s` on `TcpStream::connect`, while Windows TCP SYN retries on a closed loopback port can take ~2 s before returning `WSAECONNREFUSED`, causing `kio::clock::timeout(PROBE, connect)` to elapse instead of returning `Ok(Err(_))`. Fix the probe/timeout or connection-refusal handling at its root cause rather than weakening the test, and verify on Windows by dispatching `platform.yml` on the branch.
4. **`kuic` `simulcast_reopens_top_rung` seed failure** (`rs/kuic/src/tests/probe.rs:1567-1615`):
   Reproduce the failing seed from run `52120015508` with `just rs quic-sim` on current `main`. Diagnose and fix the probing/CC regression in `rs/kuic` without loosening `RISE` or dropping seeds, and verify all `SEEDS` pass `just rs quic-sim`.

Validation: run `just check`, `moq-tokio` clippy without `json`, `moq-net` rustdoc with `-D warnings`, `just rs quic-sim`, and dispatch `.github/workflows/platform.yml` on the branch to verify Windows `moq-relay` tests.

Public API: none. Wire: none.

## Closes

- [#14583](https://github.com/moq-dev/moq/issues/14583)
