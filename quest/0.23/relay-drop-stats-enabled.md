# [S] Drop legacy stats.enabled from moq-relay

## Goal

Remove the legacy `stats.enabled` config field, `--stats-enabled` CLI flag, and `MOQ_STATS_ENABLED` env var from `moq-relay`, leaving `stats.mode` (`off` | `aggregate` | `full`) as the single way to configure relay stats collection while reporting removed spellings via `moq_tokio::cli::Deprecated`.

Non-goals: changing `stats.mode`'s default behavior (handled separately in `0.22.x`).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Drop legacy `stats.enabled` in `0.23` and file downstream migration issues (rejected: keeping the boolean alias alongside `stats.mode`).

Downstream migration issues filed:
- [moq-dev/moq.pro#6812](https://github.com/moq-dev/moq.pro/issues/6812)
- [kixel-ai/kixel.ai#629](https://github.com/kixel-ai/kixel.ai/issues/629)

Steps:
- `rs/moq-relay/src/stats.rs`: remove public `Config::enabled` and the conflict check between `--stats-enabled` and `--stats-mode=off|aggregate`. Keep hidden deprecated CLI/env/TOML spellings feeding `moq_tokio::cli::Deprecated` naming `stats.mode = "full"` / `--stats-mode=full` / `MOQ_STATS_MODE=full` per `rs/AGENTS.md`.
- Update all in-repo callers, tests, NixOS modules (`infra/`), and docs (`doc/bin/relay/`) to use `stats.mode = "full"` / `--stats-mode=full`.
- Mark PR with `!` and document the removal under `## Impact` for `MIGRATE.md`.

Public API: breaking removal of `moq_relay::stats::Config::enabled`, `--stats-enabled`, `MOQ_STATS_ENABLED`, and `stats.enabled`. Wire: none.

## Related

- [Default moq-relay stats.mode to aggregate when internal.listen is set](/quest/0.22.x/relay-stats-aggregate-default.md) - makes aggregate mode the default for `/metrics`
