# [S] Fix moq-relay handoff connect flake under load

## Goal

`moq-relay`'s Linux-only `handoff::a_new_relay_takes_over_while_the_old_one_drains` (`rs/moq-relay/tests/integration/handoff.rs`) connects reliably under host load by diagnosing which dial fails and fixing the demonstrated root cause, never via retries or raised timeouts.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12331](https://github.com/moq-dev/moq/issues/12331) (failed once under host load during [moq-dev/moq#12269](https://github.com/moq-dev/moq/pull/12269) validation at `rs/moq-relay/tests/integration/handoff.rs:100`: `connect failed`). Follows the [epic rules](/quest/0.22.x/test-flakes-6/README.md).

Unconfirmed leads to check during diagnosis:
- `established()` (`rs/moq-relay/tests/integration/handoff.rs:96-101`) is called by both pre-takeover and post-takeover dials (`connect` and `stays`) and calls `.expect("connect failed")` (which formats the underlying error via `Debug`, though the original report did not retain the rest of the panic line).
- `moq_net::server::DEFAULT_TIMEOUT` is 30 s (`rs/moq-relay/src/internal.rs:138`, `rs/moq-relay/src/web.rs:250`), and `rs/moq-relay/src/relay.rs:774-778` signals `ready.send_replace(Startup::Serving)` after `handoff.took().await` (noting that listeners already queue arrivals until accept loops run). Check whether the failure is a handshake/connect timeout under scheduling contention, a reuseport/socket-filter transition race during handoff, or a startup ordering gap.

Approach:
- Reproduce the failure under controlled slowdowns (slowing only the code under test, e.g. pinning with `taskset` or injecting delays, never loading host CPU) to capture which dial fails and the exact `Err` returned.
- Fix the demonstrated root cause in production or test setup without adding retries or raising timeouts, and add a deterministic regression test for that failure mode.

Public API: none. Wire: none.

## Hosts

- linux - `handoff.rs` is gated on `#![cfg(target_os = "linux")]`

## Closes

- [#12331](https://github.com/moq-dev/moq/issues/12331)
