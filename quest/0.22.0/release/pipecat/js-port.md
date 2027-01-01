# [M] Port @pipecat-ai/moq-transport to @moq/* 0.22.x

## Goal

A clean `moq/0.22` branch on `kixelated/pipecat-client-web-transports`
(based on upstream `pipecat-ai/pipecat-client-web-transports` `main`) runs
`@pipecat-ai/moq-transport` on published `@moq/*` `0.22.x` packages,
preserves `MoqTransport`'s public contract (including initial-dial retries
across `relayRetryTimeoutMs`), passes `npm run build` (Parcel + TypeScript
declaration emit), `npm run lint`, and `npm test`, and is ready for paired
browser E2E validation.

Done when the `moq/0.22` branch is pushed to
`kixelated/pipecat-client-web-transports` with all build, lint, and unit
checks green (do not open an upstream PR on
`pipecat-ai/pipecat-client-web-transports` until
[e2e-validation.md](/quest/0.22.0/release/pipecat/e2e-validation.md)
completes paired browser validation). Delete this quest once the branch is
ready and verified.

## Plan

Follow `origin/release:js/{net,publish,watch,json,hang,signals}/MIGRATE.md`
strictly against the published `0.22.x` npm releases (not unreleased `main`
`0.23`), using [`moq-dev/demos`](https://github.com/moq-dev/demos) `voice/`
as a working `0.22.x` reference.

1. **Dependencies (`transports/moq-transport/package.json`):**
   - Bump `@moq/hang`, `@moq/json`, `@moq/net`, `@moq/publish`,
     `@moq/signals`, and `@moq/watch` to `^0.22.x` and add `@moq/clock`
     `^0.22.1` (or import `Clock` via `@moq/net` re-export; check Parcel
     resolution and `.d.ts` emit against the repo's TypeScript `^5.5.4`).

2. **Transport port (`transports/moq-transport/src/moqTransport.ts`):**
   - **Durations:** replace `Moq.Time.Milli` casts with
     `Clock.Duration.millis(...)` across `Moq.Connection` `backoff`,
     `Watch.Sync`, and `eff.timer(fn, Clock.Duration.millis(...))`.
   - **Connection & initial-dial retry (critical behavioral change):**
     rename `delay: { timeout }` to `backoff: { timeout: Clock.Duration.millis(...) }`.
     In `@moq/net` `0.22.x`, a `Connection` whose **first** dial fails ends
     with `connection.error` instead of retrying (only established sessions
     reconnect with backoff). Preserve `MoqTransport`'s `relayRetryTimeoutMs`
     contract across initial cold-start / unreachable-relay dials in
     `_boundRelayAttempts` (stopping immediately on auth refusal and giving
     up cleanly once `relayRetryTimeoutMs` elapses).
   - **Publish pipeline:**
     - `microphone.out.error` → `microphone.out.state`: handle **both**
       `state.kind === "ended" && state.reason === "dismissed"` (refused
       permission, previously `NotAllowedError` on `out.error`, mapped to
       the permission-denied `DeviceError`) and
       `state.kind === "ended" && state.reason === "error"` (`state.error`)
       across `onDeviceError`, `enableMic`, and `isMicEnabled`.
     - `Publish.Audio.Encoder`: `codec: "opus"` →
       `config: { codec: "opus" }`.
     - `publishBroadcast.net` → `publishBroadcast.out.active`.
   - **Watch pipeline:**
     - `Watch.Broadcast`: `announced` → `follow`.
     - `Watch.Sync`: drop `probe`, rename `buffer` → `lookahead`
       (`Clock.Duration`).
     - `Watch.Audio.Source`: drop `supported` (`Watch.Audio.Decoder.supported`
       was removed).
     - `Watch.Audio.Emitter`: `source` → `decoder`.
   - **RTVI transcript stream:**
     - Publish: `active.createTrack(merged.transcriptTrack, { compression: "deflate" })`,
       drop `compression` from `new Json.Stream.Producer({ track })`, and
       pass an explicit `Moq.Time.Timestamp` to `producer.append(record, at)`
       (`Moq.Time.Timestamp.unscaled(0n)` on the untimed track, or
       `Json.next(track, Moq.Time.Timestamp.now())` with
       `timescale: Moq.Time.Timescale.MILLI`).
     - Subscribe: replace `origin.request(botPath, { announced: true })`
       with `origin.follow(botPath)`, replace
       `botBroadcast.track(name).subscribe({ priority: 0 })` with
       `.subscribe()` (passing `{ priority: 0 }` now throws `TypeError`),
       and drop `compression` from `new Json.Stream.Consumer({ track })`.
     - **Unwrap `Timed<TranscriptRecord>` (silent bug trap):**
       `consumer.next()` now resolves `{ value, at }` instead of the raw
       record. Update `_drainTranscript` to unwrap `timed.value` so RTVI
       messages are not silently dropped.

3. **Build, lint, and tests:**
   - Update `tests/src/transports/moq.spec.ts` and
     `tests/src/deviceContract/fakes/moq.ts` to match `0.22.x` shapes (note:
     check whether `@moq/hang` ESM imports in Vitest still need mocking and
     add unit tests specifically covering `Timed` unwrapping,
     `microphone.out.state` ended/`dismissed` (permission denied) and
     ended/`error` handling across `onDeviceError`/`enableMic`/`isMicEnabled`,
     and initial-dial retry after first-dial `connection.error`).
   - Run `npm run build`, `npm run lint`, and `npm test` across the
     workspace, verifying `@parcel/transformer-typescript-types` emits clean
     `dist/index.d.ts` under the workspace's TypeScript version.

Public API: none. Wire: none (in `moq-dev/moq`).

## Related

- [Adopt MoQ 0.22.x in Pipecat](/quest/0.22.0/release/pipecat/README.md) -
  parent epic and wire decisions
- [Port Pipecat Python MOQTransport to moq-rs 0.22.x](/quest/0.22.0/release/pipecat/python-port.md) -
  parallel Python-side port
