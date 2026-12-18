# [XS] Drive moq-srt's listener from kodecs-srt's armed timers

## Goal

`moq-srt`'s `ListenerTask` sleeps until `MultiplexListener::next_timer(now)` instead of polling on the fixed 100 ms `TICK`, now that `kodecs-srt` `0.5` arms only due timers. Public `moq-srt` API and wire behavior stay unchanged.

## Plan

The rest of the `kodecs-srt` `0.5` adoption (injected RNG, typed `RejectReason`, deleting `refusal()`) landed with the Dependabot cargo group bump ([moq-dev/moq#12169](https://github.com/moq-dev/moq/pull/12169)).

- Drive `ListenerTask` in `rs/moq-srt/src/srt.rs` from `MultiplexListener::next_timer(now)` instead of the fixed `TICK`, keeping `open.retain` cleanup when timers fire or sessions close.
- Confirm `DuplexConnection::next_timer` armed-only deadlines need no driver changes.
- Verify with `moq-srt` unit/integration tests.

Public API: none. Wire: none.

## Closes

- [#11448](https://github.com/moq-dev/moq/issues/11448)
