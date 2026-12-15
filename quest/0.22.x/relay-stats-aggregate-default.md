# [S] Default moq-relay stats.mode to aggregate when internal.listen is set

## Goal

When `moq-relay` has `internal.listen` configured and neither `stats.mode` nor `stats.enabled` is set, the relay defaults to `stats.mode = "aggregate"` so `/metrics` reports real traffic and session counters out of the box instead of all zeros; explicit `stats.mode = "off"` (`--stats-mode=off`) opts out.

Non-goals: enabling `stats.mode = "full"` by default, or removing the legacy `stats.enabled` alias (handled in breaking `0.23`).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Default `stats.mode` to `Aggregate` when `internal.listen` is set (patch-safe in `0.22.x`), and drop legacy `stats.enabled` separately in `0.23` (rejected: keeping `stats.mode = Off`; keeping `stats.enabled` permanently).

Steps:
- `rs/moq-relay/src/stats.rs` & `rs/moq-relay/src/relay.rs`: thread whether `internal.listen` (or an embedder-supplied internal listener) is active into effective stats mode resolution so `mode: None, enabled: false` resolves to `Mode::Aggregate` when the internal listener is enabled and `Mode::Off` otherwise.
- Preserve explicit overrides: `stats.mode = Some(Mode::Off)` stays `Off` even with `internal.listen`, and `stats.enabled = true` / `stats.mode = Some(Mode::Full)` stays `Full`.
- Update doc comments in `rs/moq-relay/src/stats.rs` and `doc/bin/relay/` (`/metrics` and `config.md`).
- Add unit/integration tests confirming `/metrics` counts traffic with `internal.listen` and untouched `[stats]`, and stays zero when `stats.mode = "off"`.

Public API: default behavior change only (no CLI/config/signature break). Wire: none.

## Related

- [Drop legacy stats.enabled from moq-relay](/quest/0.23/relay-drop-stats-enabled.md) - removes the legacy boolean alias in 0.23
