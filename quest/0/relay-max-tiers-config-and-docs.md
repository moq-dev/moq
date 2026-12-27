# [S] Expose max_tiers config and document tier-cap and timeliness metrics in moq-relay

## Goal

Before the next `release` cut ships `#14392`, expose `moq_net::stats::Config::max_tiers` in `moq-relay`'s TOML/CLI configuration (currently `Config::registry` in `rs/moq-relay/src/stats.rs:49-51` is `#[usage(skip)] #[serde(skip)]`) so operators are not trapped behind an unconfigurable 64-lifetime-tier hard refusal cliff (403 / retag session disconnect), and document both the tier-cap behavior and the six new internal `/metrics` timeliness/drop Prometheus series in `doc/bin/relay/`.

Non-goals: changing the default cap of 64 named tiers, changing Prometheus metric names, or modifying `moq-net` stats semantics.

## Plan

Verified state on `main`:

- `#14392` (`2e90d83bec`) added `moq_net::stats::Config::max_tiers` (default 64, never freeing retired tiers for the process lifetime) and made `moq-relay` hard-refuse new sessions/HTTP reads with HTTP 403 (`rs/moq-relay/src/auth.rs:386`, `web.rs:1118`) and kill revalidated sessions switching to a 65th tier (`auth.rs:743`, `refresh.rs:765`), plus added six `/metrics` series (`moq_relay_egress_lag_bytes`, `moq_relay_ingress_drift_bytes`, `moq_relay_dropped_{bytes,frames,groups}_total`, `moq_relay_ingress_timestamp_regressions_total`).
- `moq-relay` currently exposes no TOML or CLI setting for `max_tiers`, and `doc/bin/relay/` documents neither the 64-tier cliff nor the six new `/metrics` series.

Steps:

1. **Expose `max_tiers` in `moq-relay` config (`rs/moq-relay/src/config.rs`, `internal.rs` / `stats` wiring)**:
   - Add an optional `max_tiers: Option<usize>` setting nested under the existing stats/metrics config section (following `AGENTS.md` config nesting) and corresponding CLI flag, defaulting to `64` and rejecting `0` or absurdly invalid values cleanly.
   - Pass the configured value into `moq_net::stats::Config::max_tiers`.
   - Add unit/integration tests covering TOML + CLI parsing and admitting >64 tiers when raised.
2. **Document in `doc/bin/relay/` (`config.md` and metrics/observability docs)**:
   - Document `max_tiers`, explain that retired tiers stay reserved for the process lifetime (and that exceeding the limit returns 403 / disconnects retagged sessions), and document all six new internal `/metrics` series (including bucket lower-bound `_sum` semantics).

Validation:

- Run `just rs fast moq-relay`, `bun run --cwd doc check`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: additive `moq-relay` TOML/CLI config field for `max_tiers`. Wire: none.
