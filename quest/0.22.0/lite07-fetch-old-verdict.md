# [S] Preserve SUBSCRIBE_OLD verdicts on moq-lite-07 fetches and range recoveries

## Goal

Preserve the publisher's `SUBSCRIBE_OLD` verdict and `max_age` through `moq-lite-07` one-shot `SUBSCRIBE` fetches and range recoveries in both `rs/moq-net` and `js/net` instead of eagerly rejecting with `NotFound` on `SUBSCRIBE_START`, so multi-hop `fetch_group` matches in-process `StreamError::Old` and relays record stale verdicts, without changing `moq-transport` mapping or wire formats.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11053](https://github.com/moq-dev/moq/issues/11053). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped `moq-net` and `@moq/net` (Cross-Package Sync).

Verified state on `main`:
- On `moq-lite-07`, when a publisher answers an unservable one-shot bounded `SUBSCRIBE` (`[key, key+1)`) for a max-age-expired group (`Hole::Old { max_age }`), `TrackRun::resolve` (`rs/moq-net/src/lite/publisher.rs:6222-6325`) sends `SUBSCRIBE_START` first and `SUBSCRIBE_OLD { groups, max_age }` second.
- Rust one-shot fetch (`rs/moq-net/src/lite/subscriber.rs:8178-8188`): `SubFillRun::poll` handles `SubscribeResponse::Start` with `start.start.is_none_or(|s| s > key)` by immediately taking the unaccepted request and rejecting it with `StreamError::NotFound`. When `SubscribeResponse::Old` arrives right after (`subscriber.rs:8212-8221`), `take_unaccepted()` is already `None`, so `req.reject_old(old.max_age)` (`fill.rs:2139-2145`) never runs.
- Rust range recovery (`rs/moq-net/src/lite/subscriber/fills.rs:949-989`): similarly marks the range answered as `NotFound` on `Start`, then clamps `Old` against `answered` and discards it.
- JS parity (`js/net/src/lite/subscriber.ts:2407-2427` `#readFetchSubscribe` and `2820-2851` `#recoveryResponses`): identical bug, setting `refused ??= new NotFound(...)` or marking `answered` on `start` before `old` arrives.

Implementation guidance:
- Defer turning an out-of-range `SUBSCRIBE_START` into `NotFound` until stream FIN (or until no `SUBSCRIBE_OLD` / `SUBSCRIBE_SKIP` / `SUBSCRIBE_DROP` verdict names the key/range), so an immediately following `SUBSCRIBE_OLD` rejects with `StreamError::Old` / records `Hole::stale(max_age)` in both `SubFillRun` and `RangeFills`.
- Apply the matching fix in `js/net/src/lite/subscriber.ts` (`#readFetchSubscribe` and `#recoveryResponses`).
- Add regression tests in Rust (multi-hop relay `fetch_group` returning `StreamError::Old` and recording stale verdict) and JS, and run `just test interop --all`. Check `verify-subscribe` TLA+ if any message-ordering invariant is affected.

Public API: none. Wire: none.

## Closes

- [#11053](https://github.com/moq-dev/moq/issues/11053)
