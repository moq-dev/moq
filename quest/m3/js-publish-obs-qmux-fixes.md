# [S] Fix @moq/publish empty-device permission, @moq/obs stats poll exit, and @moq/qmux closing write

## Goal

Fix three verified bugs in shipped JS packages: `@moq/publish` never treats an empty device list as a permission grant, `@moq/obs` keeps collecting stats after a transient RPC failure, and `@moq/qmux`'s `WebSocketStream` ponyfill rejects writes once the underlying WebSocket enters `CLOSING`.

Non-goals: breaking public JS APIs or changing wire formats.

## Plan

Combines [moq-dev/moq#10222](https://github.com/moq-dev/moq/issues/10222), [moq-dev/moq#10221](https://github.com/moq-dev/moq/issues/10221), and [moq-dev/moq#10220](https://github.com/moq-dev/moq/issues/10220).

Steps:
1. **`@moq/publish` (`js/publish/src/source/device.ts`, `#10222`):** do not set `this.#out.permission.set(true)` at `device.ts:133` before checking `!devices.length` at `:136` (currently an empty `${this.kind}input` list passes `devices.some(d => d.deviceId === "")` as `false` and falls through into `permission.set(true)`, causing `requestPermission()` at `:168` to return early under `prompt`). Keep device inventory separate from permission state and add unit tests covering empty device lists under `prompt` permission.
2. **`@moq/obs` (`js/obs/src/obs.ts`, `#10221`):** in `#poll()`, on a failed `GetStreamStatus` / `GetStats` RPC, clear `#stats` to `undefined`, reset `previous` (avoiding stale bitrate deltas), sleep `POLL`, and continue polling until `abort.aborted` or session close instead of returning permanently. Add a unit test with a transient RPC error followed by recovery.
3. **`@moq/qmux` (`js/qmux/src/web-socket-stream.ts`, `#10220`):** reject in `writable.write` when `ws.readyState !== OPEN` (covering `CLOSING` before `onclose` fires) without prematurely settling `closed`, so `ws.onclose` still delivers the peer's close code and reason. Add a unit test writing during `CLOSING`.

Public API: none. Wire: none.

## Closes

- [#10222](https://github.com/moq-dev/moq/issues/10222)
- [#10221](https://github.com/moq-dev/moq/issues/10221)
- [#10220](https://github.com/moq-dev/moq/issues/10220)
