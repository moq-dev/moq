# [S] Migrate bench and test harnesses to moq-relay --ready-file and ephemeral ports

## Goal

Migrate `moq-relay` benchmark and test startup harnesses (`bench/relay.sh`, `test/lib/harness.sh`'s `harness_ready`, and `rs/xtask/src/harness.rs` where it waits on local `moq-relay` startup) onto `moq-relay`'s `--ready-file` JSON contract from [relay-listener-and-peer-telemetry.md](/quest/0.23.x/relay-listener-and-peer-telemetry.md) with `:0` ephemeral listener binds, deleting `bench/relay.sh`'s `RANDOM` port collision retries and `lsof` / `/dev/tcp` `sleep 0.1` polling loops.

Non-goals: adding a second readiness CLI flag or schema to `moq-relay` (`--ready-file` / `MOQ_READY_FILE` is already settled and owned by [relay-listener-and-peer-telemetry.md](/quest/0.23.x/relay-listener-and-peer-telemetry.md), alongside existing `sd_notify::NotifyState::Ready` and `Ready` watch channel at `rs/moq-relay/src/relay.rs:932-936`); changing non-relay HTTP waits (such as `test/transcode/run.sh:79` HLS playlist readiness, `test/whip-whep.sh:36` WebRTC signaling readiness, or `test/smoke/cloudflare.sh` external relay waits); modifying JS interop driver retries (split into parallel [harness-remove-js-throttle-and-test-retries.md](/quest/0.22.0/harness-remove-js-throttle-and-test-retries.md)).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ remove `bench/relay.sh` port-collision retries and `lsof` / `curl` relay-startup polling once `--ready-file` lands in `0.23.x`.

### Verified baseline

- `bench/relay.sh:168-206`: picks `RANDOM` ports with up to 5 retry attempts on collision and polls `/dev/tcp` + `lsof` + `bench/runtime.py` in a 100× `sleep 0.1` (10 s) loop to detect when `moq-relay` owns its TCP, UDP, and stream sockets.
- `test/lib/harness.sh` (`harness_ready`) and `rs/xtask/src/harness.rs:103-132` (`harness wait`): poll local `moq-relay` HTTP endpoints via `curl` in a `std::thread::sleep(50ms | 1000ms)` loop instead of consuming `--ready-file`.
- `rs/moq-relay/src/relay.rs:36-53, 932-936`: already exposes `Ready` and emits `sd_notify::NotifyState::Ready`, which [relay-listener-and-peer-telemetry.md](/quest/0.23.x/relay-listener-and-peer-telemetry.md) pairs with atomic `--ready-file` JSON (`version`, `pid`, `listeners`).

### Approach

1. **Migrate `bench/relay.sh` (and `bench/README.md`)**:
   - Pass `--ready-file <tmp_path>` and `:0` ephemeral bind addresses to `moq-relay`, await the atomic ready file (failing fast if the relay PID exits first), parse the bound `listeners` addresses from JSON, and delete the 5-attempt `RANDOM` port collision loop and `lsof` / `/dev/tcp` polling.
   - Update `bench/README.md` to document `--ready-file` startup once migrated.
2. **Migrate local `moq-relay` startup callers in `test/lib/harness.sh` / `rs/xtask/src/harness.rs`**:
   - Switch `harness_ready` / `xtask harness wait` for local `moq-relay` processes to consume `--ready-file` (watching the parent dir or waiting without fixed port guessing), keeping generic HTTP wait support only for non-relay services and remote URLs.
3. **Verify**: Confirm failed relay startup exits immediately without hanging the harness, run `just gh test`, `just bench-relay` smoke check, `just test interop --changed origin/main`, and `just ci`.

Public API: none. Wire: none.

## Required

- [Expose moq-relay bound listeners and peer metadata as structured JSON](/quest/0.23.x/relay-listener-and-peer-telemetry.md) - ships `--ready-file` / `MOQ_READY_FILE`, atomic JSON schema, and `:0` ephemeral listener reporting

## Related

- [Remove interop reload retries, test sleep polls, and JS load-average throttling](/quest/0.22.0/harness-remove-js-throttle-and-test-retries.md) - sibling JS/interop harness cleanup quest
