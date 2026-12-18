# [S] Reduce moq-hls Send proof recursion depth and gate it in send-depth

## Goal

Reduce `moq-hls`'s `Send` proof recursion depth (without raising `recursion_limit`) so both `--no-default-features --features async` and default `server` features pass the flake's pinned nightly with `-D recursion_depth_exceeding_limit`, and add `moq-hls` to `sh/rs/send-depth.sh` and `sh/rs/select.sh`.

Non-goals: raising `#![recursion_limit]` or weakening `-D recursion_depth_exceeding_limit`.

## Plan

Culprit: [moq-dev/moq#12202](https://github.com/moq-dev/moq/pull/12202) (LL-HLS byte-range parts) added fields that pushed `moq-hls`'s spawned future `Send` proofs (`FollowIdentities: Send` at `rs/moq-hls/src/export/include.rs:278` under `--no-default-features --features async`, and `server::Follow: Send` under default `server` features) past rustc's default recursion limit on the pinned nightly. Because `sh/rs/send-depth.sh` does not yet check `moq-hls`, this breaks weekly fuzz builds once `fuzz/Cargo.toml` depends on `moq-hls` (and will become a hard error on future stable Rust).

Steps:
- Reproduce both overflows on the flake's pinned nightly (`.#rust-nightly`) with `RUSTFLAGS="-D recursion_depth_exceeding_limit"` for `cargo check -p moq-hls --lib --no-default-features --features async` and `cargo check -p moq-hls --lib`.
- Cut the `Send` proof recursion chain (`FollowIdentities` -> `kio::Producer<Current>` -> `Identity` -> `renditions::Producer` -> `Fanout` -> `renditions::Feed` -> `Weak<Rendition>` -> `Rendition` -> ...) by erasing or restructuring deep nested field types (as [moq-dev/moq#11318](https://github.com/moq-dev/moq/pull/11318) did for `moq-relay`, without raising `recursion_limit`).
- Add `moq-hls` checks (both `--no-default-features --features async` and default `server` features) to `sh/rs/send-depth.sh`, widen the `wants` pattern in `sh/rs/select.sh` to include `moq-hls`, and update `sh/rs/select.test.py`.
- Verify `just rs send-depth` and `just ci` pass cleanly.

Public API: none. Wire: none.

## Closes

- [#12437](https://github.com/moq-dev/moq/issues/12437)
