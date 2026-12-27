# [M] Split session Failure kinds, expose two-phase drain-forced metrics, and log %err on Lite exits

## Goal

Enable <60-second relay disconnect and two-phase deploy-drain triage on `moq.pro` and `obs` by logging `%err` on Lite session termination, splitting `Failure::Application` into typed session failure kinds across `moq-net`, `moq-stats`, `@moq/stats`, and `/metrics` without breaking published `outcomes.json` readers, and exposing external-phase drain-forced counts on `/metrics`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` resilience & observability audit):
- ✅ Split `Failure::Application` into typed kinds (`protocol_violation`, `unauthorized`, `too_many_requests`, keeping `application` for remaining internal/application errors) on `#[non_exhaustive]` `Failure`/`Failures` AND expose `GoawayTimeout` separately on a drain-forced Prometheus counter rather than counting intentional drain cutoffs inside `Failure` / `sessions_failed` (rejected: counting `GoawayTimeout` inside `Failure`/`sessions_failed`; keeping 4 coarse `Failure` kinds).

Decided 2026-12-27 (maintainer): ✅ shift both halves back one cycle: this quest ships the tolerant readers and the shim in `0.23`, and [session-failure-kinds-024](/quest/0.24/session-failure-kinds-024.md) removes the shim in `0.24`, because published `0.22` readers reject an unknown `Outcome::Failed` reason (rejected: returning only the reader fallback to `0.22.x`; shipping both halves in `0.23`).

Verified state on `main`:
- `rs/moq-net/src/lite/session.rs:629`: `Err(err @ (Error::Transport(_) | Error::IdleTimeout)) => { tracing::info!("session terminated"); ... }` omits `%err`, unlike `rs/moq-net/src/ietf/session.rs:655` (`tracing::info!(%err, "session terminated")`), leaving operators unable to distinguish idle timeout from QUIC reset or socket failure in relay logs.
- `rs/moq-net/src/stats/outcomes.rs:156-255`: `Failure` and `Failures` are both `#[non_exhaustive]`, exposing only `idle_timeout`, `transport`, `application`, and `expired`. `ProtocolViolation`, `Unauthorized`, `TooManyRequests`, `Version`, `Timeout`, `Internal`, and `MalformedAuthToken` all collapse into `application`, while `GoawayTimeout` maps to `None`.
- Wire compatibility hazard on `<label>/outcomes.json`: `Outcome::Failed` serializes `reason: Failure`, which published `@moq/stats` parses with a closed `z.enum(["idle_timeout", "transport", "application", "expired"])` (`js/stats/src/frame.ts:237`) and published Rust `Failure` deserializes without `#[serde(other)]`. The repo already handles this exact rollout pattern for `RefusalKind::Limit` via a `TEMPORARY MIGRATION` shim in `rs/moq-stats/src/produce.rs:1120-1127` paired with a `0.23` cleanup quest (`/quest/0.23/auth-limit-refusal-023.md`).
- `rs/moq-relay/src/shutdown.rs:505-530,899-917` and `rs/moq-relay/src/internal.rs:768-772`: in a single-phase final drain, `Draining::drop` increments `forced` right as `Relay::run` exits, so Prometheus scrapes rely on `moq_relay_draining_sessions` plus the exit log; in a two-phase drain (`Config::cluster_shutdown`), the relay stays up after the external client drain ends while cluster links drain, making an external-phase forced counter reliably scrapeable.

Implementation:
- **Lite termination logging (`rs/moq-net/src/lite/session.rs:629`)**: log `%err`, negotiated `version`, and `transport` on `"session terminated"` (and keep `ietf/session.rs:655` aligned).
- **Typed `Failure` breakdown with `0.22` reader safety (`rs/moq-net/src/stats/outcomes.rs`, `rs/moq-stats/src/{aggregate,produce}.rs`, `js/stats/src/frame.ts`, `rs/moq-relay/src/internal.rs`)**:
  - Add `ProtocolViolation`, `Unauthorized`, and `TooManyRequests` variants to `#[non_exhaustive]` `Failure` (with `#[serde(other)]` / unknown-reason fallback to `Application` so `0.23`+ Rust readers tolerate future reasons), plus matching `pub` fields `protocol_violation`, `unauthorized`, `too_many_requests` on `#[non_exhaustive]` `Failures`, updating `Failure::ALL`, `Failure::as_str`, `Failure::of`, `Failures::{count, add, regressed}`, and `FailureCounters`.
  - Map `SessionError::ProtocolViolation` -> `ProtocolViolation`; `SessionError::Unauthorized | SessionError::MalformedAuthToken` -> `Unauthorized`; `SessionError::TooManyRequests` -> `TooManyRequests`; keep `SessionError::Expired` -> `Expired`, `SessionError::Cancel | SessionError::GoawayTimeout` -> `None`, and remaining session errors -> `Application`.
  - Add a `TEMPORARY MIGRATION` shim in `rs/moq-stats/src/produce.rs` (beside `RefusalKind::Limit` at `:1120`) mapping the three new `Failure` kinds to `Failure::Application` on individual `Outcome::Failed` records during `0.23`, while aggregate counters, `Outcome::Summary`, and `/metrics` carry the new kinds immediately. Reference `/quest/0.24/session-failure-kinds-024.md` for removal in `0.24`.
  - Update `js/stats/src/frame.ts` (`FailuresSchema` gains optional `protocol_violation`, `unauthorized`, `too_many_requests` counters, and `OutcomeSchema` `"failed"` `reason` wraps `z.enum(...)` in `z.pipe(z.string(), z.catch(..., "application"))` mirroring `OutcomeSchema` `"refused"` at `:223`, without widening the public TS union until `0.24`).
  - Update `rs/moq-relay/src/internal.rs` so `moq_relay_sessions_failed_total{kind,tier}` emits all new kinds.
- **Two-phase external drain-forced counter (`rs/moq-relay/src/internal.rs`, `rs/moq-relay/src/shutdown.rs`)**:
  - Export `moq_relay_drain_forced_total{tier}` on `/metrics` for forced closes from the external phase of a two-phase drain (`Config::cluster_shutdown`, where the process remains running during the subsequent cluster drain and scrapes observe the count). Document on the metric that single-phase final drains exit at the deadline and are observed via `moq_relay_draining_sessions` and the exit log.

Verification:
- Unit and integration tests in `rs/moq-net`, `rs/moq-stats`, `rs/moq-relay`, and `js/stats`:
  - `Failure::of` maps every `SessionError` to its expected `Failure` kind (`Cancel`/`GoawayTimeout` -> `None`), and unknown wire strings deserialize as `Failure::Application` in both Rust and `@moq/stats`.
  - `OutcomeTrack::write` emits `"application"` on individual `Outcome::Failed` records during `0.23` while `Outcome::Summary`, `moq-stats` aggregates, and `moq_relay_sessions_failed_total{kind}` carry the new kinds.
  - Two-phase drain test verifying `moq_relay_drain_forced_total{tier}` reports forced external sessions while the cluster phase is still running.
- Run `quest gate cargo test -p moq-net -p moq-stats -p moq-relay`, `quest gate just js test`, and `quest gate just api-diff --deny`.

Public API: additive (new variants/fields on `#[non_exhaustive]` `moq_net::stats::{Failure, Failures}`; optional fields on `@moq/stats` `FailuresSchema`; new Prometheus labels and external-drain counter on `moq-relay` `/metrics`). Wire: additive optional keys on `.stats` `sessions_failed` aggregates; individual `Outcome::Failed` records keep `0.22` reader compatibility via the temporary shim removed in `/quest/0.24/session-failure-kinds-024.md`.

## Related

- [Widen @moq/stats OutcomeSchema and emit typed failure kinds on outcomes.json in 0.24](/quest/0.24/session-failure-kinds-024.md) - removes the `0.23` `Outcome::Failed` shim and widens the TS union in `0.24`
- [Widen @moq/auth RefusalSchema and emit limit on outcomes.json in 0.23](/quest/0.23/auth-limit-refusal-023.md) - precedent for the `0.22.x` -> `0.23` outcomes-track rollout
