# [S] Adopt kodecs-srt 0.5.0 RNG, armed timers, and RejectReason

## Goal

`moq-srt` upgrades to `kodecs-srt` `0.5.0`, adopting its injected RNG, armed-only listener timers, and direct `Action::RejectConnection` reject reasons while deleting the temporary byte-36 `refusal()` serializer workaround in `rs/moq-srt/src/srt.rs`. Public `moq-srt` API and wire behavior stay unchanged.

## Plan

Combines the two breaking `kodecs-srt` `0.5.0` adoption follow-ups ([moq-dev/kodecs#251](https://github.com/moq-dev/kodecs/pull/251) and [moq-dev/kodecs#270](https://github.com/moq-dev/kodecs/pull/270)) into one atomic workspace bump:

- Bump `kodecs-srt` in the root `Cargo.toml` (and regenerate `Cargo.lock` / `rs/Cargo.nix`) to `0.5.0` once published.
- Pass `&mut rand::rng()` (or a seeded `StdRng` in tests) as the last argument of `MultiplexListener::new` (`rs/moq-srt/src/srt.rs`) and `Connect::new` (`rs/moq-srt/src/srt.rs` and `rs/moq-srt/src/server/test.rs`).
- Drive `ListenerTask` in `rs/moq-srt/src/srt.rs` from `MultiplexListener::next_timer(now)` instead of polling on the fixed 100 ms `TICK` (keeping `open.retain` cleanup when timers fire or sessions close).
- Delete `refusal()` in `rs/moq-srt/src/srt.rs` (added in [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185)) and read `RejectReason` directly from `Action::RejectConnection(session, reason, packet)`.
- Confirm `DuplexConnection::next_timer` armed-only deadlines and the 46,592-byte `OptionsError::SendBufferMin` bound need no driver changes (`kodecs-srt`'s 8,192-packet default stays well above it).
- Verify with `moq-srt` unit/integration tests and check `just api-diff --deny` stays clean (`kodecs-srt` is internal to `rs/moq-srt/src/srt.rs`).

## Waiting

- moq-dev/kodecs: publish `kodecs-srt` `0.5.0` on crates.io carrying [moq-dev/kodecs#251](https://github.com/moq-dev/kodecs/pull/251) and [moq-dev/kodecs#270](https://github.com/moq-dev/kodecs/pull/270) (release PR [moq-dev/kodecs#267](https://github.com/moq-dev/kodecs/pull/267)). Check: crates.io lists `kodecs-srt` `>= 0.5.0`.

## Closes

- [#11448](https://github.com/moq-dev/moq/issues/11448)
- [#11498](https://github.com/moq-dev/moq/issues/11498)
