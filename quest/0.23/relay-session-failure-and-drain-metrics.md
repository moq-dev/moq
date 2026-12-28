# [M] Split session Failure kinds, expose two-phase drain-forced metrics, and log %err on Lite exits

## Goal

Enable <60-second relay disconnect and two-phase deploy-drain triage by logging `%err` on Lite session termination, splitting `Failure::Application` into typed session failure kinds (`protocol_violation`, `unauthorized`, `too_many_requests`, keeping `application`) directly across `moq-net`, `moq-stats`, `@moq/stats`, `outcomes.json`, and `/metrics` in `0.23.0` (with zero two-cycle `outcomes.json` shim), and exposing external-phase drain-forced counts on `/metrics`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` resilience & observability audit):
- ✅ Split `Failure::Application` into typed kinds (`protocol_violation`, `unauthorized`, `too_many_requests`, keeping `application` for remaining internal/application errors) on `#[non_exhaustive]` `Failure`/`Failures` AND expose `GoawayTimeout` separately on a drain-forced Prometheus counter rather than counting intentional drain cutoffs inside `Failure` / `sessions_failed` (rejected: counting `GoawayTimeout` inside `Failure`/`sessions_failed`; keeping 4 coarse `Failure` kinds).

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan, superseding the 2026-12-27 two-cycle shim deferral): ✅ fold `session-failure-kinds-024` directly into this `0.23.0` quest: widen `@moq/stats`'s `OutcomeSchema` `"failed"` `reason` union (`"protocol_violation" | "unauthorized" | "too_many_requests" | ...`) with `z.catch(..., "application")`, add `#[serde(other)]` fallback in Rust `Failure`, and emit the new failure kinds directly on `outcomes.json` in `0.23.0` without carrying a two-cycle `TEMPORARY MIGRATION` shim into `0.24` (note in PR `## Impact` for `MIGRATE.md` to upgrade stats consumers before/with relays if reading `outcomes.json`, matching `0.23`'s breaking stats layout changes in [stats-scoped-per-level](/quest/0.23/stats-scoped-per-level.md)).

Implementation:

- **Lite termination logging (`rs/moq-net/src/lite/session.rs:629`)**: log `%err`, negotiated `version`, and `transport` on `"session terminated"` (keeping `ietf/session.rs:655` aligned).
- **Typed `Failure` breakdown directly in `0.23.0` (`rs/moq-net/src/stats/outcomes.rs`, `rs/moq-stats/src/{aggregate,produce}.rs`, `js/stats/src/frame.ts`, `rs/moq-relay/src/internal.rs`)**:
  - Add `ProtocolViolation`, `Unauthorized`, and `TooManyRequests` variants to `#[non_exhaustive]` `Failure` (with `#[serde(other)]` fallback to `Application` so `0.23+` Rust readers tolerate future reasons), plus matching `pub` fields `protocol_violation`, `unauthorized`, `too_many_requests` on `#[non_exhaustive]` `Failures`, updating `Failure::ALL`, `Failure::as_str`, `Failure::of`, `Failures::{count, add, regressed}`, and `FailureCounters`.
  - Map `SessionError::ProtocolViolation` -> `ProtocolViolation`; `SessionError::Unauthorized | SessionError::MalformedAuthToken` -> `Unauthorized`; `SessionError::TooManyRequests` -> `TooManyRequests`; keep `SessionError::Expired` -> `Expired`, `SessionError::Cancel | SessionError::GoawayTimeout` -> `None`, and remaining session errors -> `Application`.
  - Emit the typed `Failure` kinds directly on `OutcomeTrack::write` (`outcomes.json`), `Outcome::Summary`, `moq-stats` aggregates, and `moq_relay_sessions_failed_total{kind,tier}` (no temporary shim).
  - Update `js/stats/src/frame.ts`: add optional `protocol_violation`, `unauthorized`, `too_many_requests` counters to `FailuresSchema`, and widen `OutcomeSchema` `"failed"` `reason` directly to include `"protocol_violation"`, `"unauthorized"`, and `"too_many_requests"` wrapped in `z.catch(..., "application")` so future reasons remain forward-compatible. Refresh `js/stats/api/index.api.md`.
- **Two-phase external drain-forced counter (`rs/moq-relay/src/internal.rs`, `rs/moq-relay/src/shutdown.rs`)**:
  - Export `moq_relay_drain_forced_total{tier}` on `/metrics` for forced closes from the external phase of a two-phase drain (`Config::cluster_shutdown` / `Relay::builder`, where the process remains running during the subsequent cluster drain and scrapes observe the count). Document on the metric that single-phase final drains exit at the deadline and are observed via `moq_relay_draining_sessions` and the exit log.

Verification:

- Unit and integration tests in `rs/moq-net`, `rs/moq-stats`, `rs/moq-relay`, and `js/stats`:
  - `Failure::of` maps every `SessionError` to its expected `Failure` kind (`Cancel`/`GoawayTimeout` -> `None`), and unknown wire strings deserialize as `Failure::Application` in both Rust and `@moq/stats`.
  - `OutcomeTrack::write`, `Outcome::Summary`, `moq-stats` aggregates, `@moq/stats` parsing, and `moq_relay_sessions_failed_total{kind}` all round-trip the new failure kinds directly.
  - Two-phase drain test verifying `moq_relay_drain_forced_total{tier}` reports forced external sessions while the cluster phase is still running.
- Mark the PR title with `!` (for the `@moq/stats` `Outcome` union widening) and document the breaking change and `outcomes.json` upgrade order under `## Impact` for `MIGRATE.md`.
- Run `just check` and `just api-diff`.

Public API: breaking in `@moq/stats` (`Outcome` `"failed"` `reason` union widens with `"protocol_violation"`, `"unauthorized"`, `"too_many_requests"`); additive variants/fields on `#[non_exhaustive]` `moq_net::stats::{Failure, Failures}`, optional fields on `@moq/stats` `FailuresSchema`, and new Prometheus labels/counter on `moq-relay` `/metrics`. Wire: `outcomes.json` emits the new `Failure` kinds directly alongside `.stats` `sessions_failed` aggregates.

## Related

- [Widen @moq/auth TransportSchema and RefusalSchema and emit limit on outcomes.json in 0.23](/quest/0.23/auth-limit-refusal-023.md) - sibling `0.23` `outcomes.json` cleanup
- [Scope opt-in .stats per path level and bound Registry path cardinality](/quest/0.23/stats-scoped-per-level.md) - sibling `0.23` `.stats` layout break
