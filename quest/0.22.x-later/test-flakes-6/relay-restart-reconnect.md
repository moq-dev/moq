# [S] Fix relay restart reconnect flake under load

## Goal

`shutdown_signal::a_reconnecting_client_rides_out_a_restart` (`rs/moq-relay/tests/integration/shutdown_signal.rs`) passes deterministically under full-workspace CPU load without raising timeouts or adding retries, by removing the 333 ms host wall-clock race between the old relay exiting and the replacement relay accepting the publisher's redial.

## Plan

Auto-planned per [quest/README.md](/quest/README.md) (local `just check` flake reported in [moq-dev/moq#10970](https://github.com/moq-dev/moq/issues/10970), not a release check or Nightly batch). Follow [test-flakes-6](/quest/0.22.x-later/test-flakes-6/README.md) rules.

Verified root cause (`rs/moq-relay/tests/integration/shutdown_signal.rs:40,438-510`):
- `DRAIN_TIMEOUT = 1s`, `publisher.backoff.initial = max = DRAIN_TIMEOUT / 15` (~66.7 ms), and `publisher.backoff.timeout = DRAIN_TIMEOUT / 3` (333.33 ms, matching the panic at line 499).
- The test runs on host wall time (`kio::clock::host_time()` and real loopback sockets) on a single-threaded Tokio runtime.
- Once the draining relay exits (`run` finishes at line 475), its socket closes so the publisher's next redial gets connection-refused (`restart = false` in `rs/moq-net/src/reconnect.rs:784-795`), starting the 333 ms host wall-clock `backoff.timeout` countdown. Lines 478-485 then run `Relay::load(config).await`, spawn `relay.run()`, and wait for backoff + TCP connect + MoQ handshake, all racing 333 ms wall clock under CPU contention.

Implementation guidance:
- Reproduce first by slowing only the code under test (for example pinning with `taskset -c 0` or injecting a small delay before `Relay::load` in a local check).
- Fix the cause per `test-flakes-6` rules (drive reconnect timers with `kio::clock::Manual` or coordinate replacement-relay bind/readiness deterministically before the wall-clock deadline can elapse), never by simply bumping `DRAIN_TIMEOUT`.

Public API: none. Wire: none.

## Closes

- [#10970](https://github.com/moq-dev/moq/issues/10970)
