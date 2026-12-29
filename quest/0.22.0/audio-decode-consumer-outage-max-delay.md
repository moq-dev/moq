# [S] Attribute and bound moq-audio decode::Consumer post-outage overshoot past delay.max

## Goal

Reproduce and attribute the fixed ~220–245 ms post-outage overshoot of `moq_audio::decode::Consumer` past `delay.max` on a deterministic virtual clock (separating `moq-mux`'s permanent `+warmup` on `wire_max`, `decode::Consumer`'s `CONCEAL_MAX` PLC emission ahead of `Read::Gap`, and subscription order/group-expiry behavior), fix any unintended post-warmup overshoot in `rs/moq-mux` and/or `rs/moq-audio` (preserving Rust/JS container parity if `moq-mux` changes), and verify with deterministic tests that post-outage delivery honors the documented `max_delay()` contract.

Non-goals: ripping valid Opus PLC out of `moq-audio` if part of the benchmark's measured delta is `moq-dev/bench` ignoring `Read::Gap` (file a follow-up issue on `moq-dev/bench` for any harness-side gap accounting), or weakening `@moq/watch` JS latency bounds.

## Plan

Evidence in this checkout:

- Permanent `+warmup` on wire subscription (80 ms for Opus):
  - `rs/moq-audio/src/encode/encoder.rs:653-655` and `:843`: Opus sets `config.warmup = Some(moq_mux::codec::opus::WARMUP)` (80 ms).
  - `rs/moq-audio/src/decode/consumer.rs:451-458` and `:494-496`: `Prepared::subscribe` builds `moq_mux::container::Playout::new(subscribed(&options, stated), warmup)`, subscribes with `Range::ALL` (which defaults to `Order::Descending` in `rs/moq-net/src/model/subscription.rs:414-420`), and constructs `playout.consumer(track, container)`.
  - `rs/moq-mux/src/container/consumer.rs:621-624` (`wire_max`) and `:1914-1926` (`set_delay`): `let kept = delay.max.map(|max| max.saturating_add(self.warmup));` stays on `self.wire_max` even when `self.settled == true`, so `moq-net`'s `Ordered` reader waits `delay.max + 80 ms` to give up a missing group, even though `self.warming()` at `:1245-1250` only adds `self.warmup` before the reader has warmed.
  - Contract docs: `rs/moq-audio/src/decode/consumer.rs:562-565` documents `max_delay()` as excluding decoder warmup, and `rs/moq-mux/src/container/consumer.rs:595-600` documents `Playout::delay` vs `Playout::warmup`.
- 100 ms PLC concealment ahead of `Read::Gap`:
  - `rs/moq-audio/src/decode/consumer.rs:28-32` (`CONCEAL_MAX = Duration::from_millis(100)`) and `:975-1039` (`lost()` calls `conceal(resume)`, pushing up to 100 ms of concealed frames onto `self.ready` before `Read::Gap`).

Steps:

1. Build a deterministic virtual-clock reproduction (startup, warm, and post-outage paths across `delay.max` values of 150 / 350 / 750 ms with 500 ms and 1.5 s outages, direct and relayed) and instrument each stage separately: packet arrival, `moq-net` subscription `wire_max` / group expiry, `moq-mux` skip budget and pending-group shedding (also verifying whether `7fa2f3a2fa` / [#14855](https://github.com/moq-dev/moq/pull/14855) or `e6e3d0f49f` / [#14852](https://github.com/moq-dev/moq/pull/14852) changed post-outage pending-group behavior), and `moq-audio` `CONCEAL_MAX` PLC frames before `Read::Gap`.
2. Attribute the full ~220–245 ms fixed offset across stages:
   - Fix any unintended post-warmup overshoot in `rs/moq-mux` (for example, dropping `+warmup` from `wire_max` once warmed/settled if the contract excludes warmup post-startup) and/or `rs/moq-audio`.
   - If `rs/moq-mux`'s container `wire_max` / warmup retention behavior changes, mirror the change in `js/hang/src/container/consumer.ts` to preserve Rust/JS container parity.
   - If `moq-dev/bench`'s `adapters/voice-moq-native` ignoring `Read::Gap` accounts for ~100 ms of the measured delta via valid Opus PLC frames, keep Opus PLC intact in `moq-audio` and file a follow-up issue on `moq-dev/bench` with the attribution.
   - If any fixed allowance is intentionally outside `delay.max`, align `max_delay()` and its docs explicitly so the contract matches behavior.
3. Add deterministic virtual-clock regression tests in `rs/moq-mux` / `rs/moq-audio` (and `js/hang` if container logic changes) asserting that post-outage delivery honors the documented `max_delay()` contract without growing or shifting by an undocumented fixed offset, and run `just check`.

Public API: none (doc clarification only if any allowance is documented as intentional). Wire: none.

## Related

- [#7311](https://github.com/moq-dev/moq/pull/7311) (`Delay { min, max }` consumer contract)
- [#8676](https://github.com/moq-dev/moq/pull/8676) (audio playout clock placement)
- [#10588](https://github.com/moq-dev/moq/pull/10588) (`Latest` join reaching back by playout delay plus warmup)
- [#14855](https://github.com/moq-dev/moq/pull/14855) (`7fa2f3a2fa`, shedding stale pending groups for slow live readers)
- [#14852](https://github.com/moq-dev/moq/pull/14852) (`e6e3d0f49f`, keeping adjacent audio groups playable after a stall)

## Closes

- [#14844](https://github.com/moq-dev/moq/issues/14844)
