# [M] Consolidate uncovered staying Rust library suites (moq-json, moq-auth, moq-watch, moq-crypto, qmux, hang, moq-shaper, moq-msf, kuic-sock)

## Goal

Cut ~17.5k LoC and ~25 slot-seconds across the remaining uncovered staying Rust library crates (`moq-json`, `moq-auth`, `moq-watch`, `moq-crypto`, `qmux`, `hang`, `moq-shaper`, `moq-msf`, `kuic-sock`) by eliminating `MAX_GROUP_BYTES` multi-MiB debug allocations in `moq-json`, removing redundant per-version loops in `qmux`, and collapsing field-by-field unit piles into table and property suites while preserving all `klaw` models, Kani proofs, security redaction tests, and cross-language parity fixtures.

Non-goals: touching `rs/kio` (high-signal foundation crate at 7.09 s for 335 tests), retiring `js/net` or `js/qmux` LoC (skipped per 2026-12-25 decision), or weakening any Kani proof (`moq-auth/verify/path.rs`, `kuic-sock/src/udp/cmsg/proof.rs`), `klaw` model (`moq-json`), shared parity fixture (`rs/hang/fixtures/catalog-parity.json`, `json-properties`), or `just rs watch-shaped`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ consolidate these uncovered staying Rust library crates in `0.22.0` while skipping LoC churn on retiring JS protocol packages (`js/qmux`, uncovered `js/net` LoC beyond runtime wins) (rejected: also churning retiring JS LoC; skipping fast uncovered Rust crates).

Approach by crate:

1. **`rs/moq-json`** (6,759 LoC, 225 tests, **17.52 slot-s -> ~3 slot-s**, -3.5k LoC):
   - Parameterize `MAX_GROUP_BYTES` in `rs/moq-json/src/snapshot/producer.rs:423-478` (`a_guard_wakes_its_reader_unlocked` 2.07 s, `a_released_track_still_serves_a_retained_clone` 2.07 s, plus ~6 sibling tests at 0.78-0.91 s = ~9 s spent building & escaping multi-MiB `serde_json::Value` strings in debug mode to trip a size limit): verify production `MAX_GROUP_BYTES` once and use a small test limit (`Config::with_max_group_bytes` or `#[cfg(test)]` cap) in behavioral tests.
   - Prune single-case unit piles in `src/snapshot/mod.rs:60-1456` (1,401 L), `src/window/mod.rs:71-1200` (1,136 L), `src/snapshot/encoder.rs:485-1325` (841 L), `src/diff.rs:1235-1737` (503 L), and `src/stream/mod.rs:45-534` (492 L) already covered by `klaw` models, `snapshot_codec_property_reconstructs_each_json_value`, `memo_matches_the_value_diff`, and shared `json-properties` fixtures.
2. **`rs/moq-auth`** (5,802 LoC, 302 tests, 7.13 slot-s -> -3.0k LoC, -3 slot-s):
   - Collapse field-by-field JWT claim, policy, and client unit tests in `src/serve/test.rs` (1,543 L / 44 tests), `src/client.rs:685-1876` (1,192 L / 34 tests), and `src/claims.rs:292-821` (532 L / 41 tests) into declarative policy tables.
   - **Keep**: `verify/path.rs` (Kani), `serve/test.rs:21` (`refusal_fields_are_escaped_and_credentials_are_redacted`), and shared Rust-JS JWT fixture parity.
3. **`rs/moq-watch`** (5,017 LoC, 117 tests, 8.64 slot-s, 30 sleeps -> -2.8k LoC, -4.5 slot-s):
   - Consolidate repetitive pause/seek/stall/ladder unit scenarios across `src/media.rs:1706-2988` (1,314 L, 17 sleeps), `src/video/decode.rs:637-1822` (1,193 L), `src/player/test.rs` (1,171 L, 12 sleeps), and `src/playback.rs:644-1166` (530 L) into one behavioral media-pipeline suite on `Manual` clock. Keep `player::test::shaped` (`just rs watch-shaped`).
4. **`rs/qmux`** (3,045 LoC, 109 tests, 3.05 slot-s -> -1.5k LoC, -1.5 slot-s):
   - Stop looping every scenario in `rs/qmux/src/session/tests.rs:1-1369` (38 tests, 13 sleeps) across `Version::ALL`; test version-negotiation and `RESET_STREAM_AT` diffs in one table and run session flow-control/backpressure cases once on the latest version.
5. **`rs/moq-crypto`, `rs/hang`, `rs/moq-shaper`, `rs/moq-msf`, `rs/kuic-sock`** (12,733 LoC combined -> -6.7k LoC, -6 slot-s):
   - `moq-crypto/src/tls/test.rs:1-2127` (69 tests): reuse a shared `OnceLock` test cert/key fixture and collapse config/fingerprint error matrices into tables.
   - `hang/src/catalog/root/test.rs:1-1258`: keep `shared_parity_fixtures` (`fixtures/catalog-parity.json` at `:34`) and collapse redundant per-field JSON tests into table entries.
   - `moq-shaper/src/lib.rs:1439-3049` (1,615 L, 4.11 s): consolidate redundant shaping/ingress unit cases into one profile/gate property suite.
   - `moq-msf/src/test.rs:1-1015` (47 tests): keep duplicate-member and `MAX_INIT_BYTES` resolved-byte-limit DoS guards (`:13-140`), collapsing remaining per-field serde cases into one table.
   - `kuic-sock` (3,097 L, 11.13 s): keep Kani cmsg proofs (`udp/cmsg/proof.rs`) and consolidate repetitive `shard.rs:1032-1674` / `tests/udp/main.rs` cases.
6. **Validation**: run `just ci` via `quest gate`, reporting per-crate before/after test LoC, test count, slot-seconds, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [CLI tests stop waiting on real time](/quest/0.24/strict-tests/cli.md) - complementary `moq-auth` / `moq-crypto` clock cleanup
- [Consolidate moq-net integration, ietf, and moq-net-tests without cargo-mutants](/quest/0.22.0/test-consolidation/moq-net-integration-and-ietf.md) - sibling Wave-1 consolidation
