# [S] Revert #14478 (HLS history), #14384 (TS recording), #14382 (CLI --metrics), and #14439 (relay Tunnels push)

## Goal

Cleanly revert four heavy, unreleased `main`-only gateway/CLI/relay PRs before the next `release` cut: `#14478` (`d2014e95b5`, HLS shared catalog history with rescan creep, livelock, and stale `relist` bugs), `#14384` (`7c0e28d268`, +1,712 LOC MPEG-TS recording export with `#[cfg(test)] Playback::First` sprawl and relayed live misclassification), `#14382` (`ef3cb72403`, CLI `import raw --metrics` adding a third incompatible NDJSON schema), and `#14439` (`b46bba7b16`, embedded relay push/listen stuffed onto `moq_relay::kixel::Tunnels` without review): punting cleaner designs to `0.23`.

Non-goals: fixing `#14478` or `#14384` in place for `0.22`, or reverting `#14374`, `#14429`, `#14419`, `#14436`, `#14411`, or `#14477`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert all four (`#14478`, `#14384`, `#14382`, `#14439`) cleanly and punt redesigned versions to `0.23` (rejected: keeping `#14439` on `Tunnels`; fixing `#14478` in `0.22.0`). All four are unreleased (`main`-only), and `#14384`'s 15-line `moq-net/src/model/track/miss.rs` fix is already superseded by `/quest/0.22.0/history-after-live-edge-read.md`.

Exact commits to revert (reverse chronological order; do not restore deleted `quest/` files):

1. **`d2014e95b5` (`#14478`, `moq-hls` shared catalog history, 0 later touching commits)**:
   - Restores per-rendition `Since` in `rs/moq-hls/src/export/rendition/since.rs`, `renditions.rs`, and `watch.rs` cleanly.
2. **`7c0e28d268` (`#14384`, `moq-mux`/`hang`/`moq-net`/`moq-cli` MPEG-TS finished-recording pacing, 0 later touching commits)**:
   - Removes the `Playback::Recording`/`#[cfg(test)] Playback::First` branches from `rs/moq-mux/src/jitter.rs` and `ts/export.rs`, reverts `ExportSource::poll_recording`/`reopen`, `hang::catalog::Consumer::poll_caught_up`, and the bundled `rs/moq-net/src/model/track/miss.rs` edit (owned separately by `/quest/0.22.0/history-after-live-edge-read.md`).
3. **`b46bba7b16` (`#14439`, `moq-relay` embedded push/listen on `Tunnels`)**:
   - Reverts `rs/moq-relay/src/kixel.rs` and its tests; preserve `#14411`'s JSON log format changes if any conflict appears in `rs/moq-relay`.
4. **`ef3cb72403` (`#14382`, `moq-cli` `import raw --metrics`)**:
   - Removes `--metrics` from `import raw` and `doc/bin/cli/import.md`; check minor overlap in `rs/moq-cli` with `#14357` and `#14477` (keep shared `unix_micros`/`zero_micros` in `rs/moq-cli/src/moq.rs` if `#14357` or another caller uses them; otherwise revert cleanly).

Validation:

- Run `just rs fast moq-hls`, `just rs fast moq-mux`, `just rs fast moq-relay`, `just rs fast moq-cli`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: removes unreleased `main`-only CLI flag (`import raw --metrics`) and `_kixel` `moq_relay::kixel::Tunnels` push/listen methods before publication (patch-safe against `origin/release`). Wire: none.

## Related

- [Allow independent Range::ALL history reads after a finished Start::LATEST read](/quest/0.22.0/history-after-live-edge-read.md) - cleanly owns the `moq-net` history read fix previously bundled inside `#14384`
- [Redesign HLS catalog history, TS recording export, and unified CLI metrics in 0.23](/quest/0.23/hls-history-ts-recording-and-cli-metrics.md) - `0.23` successor for `#14478`, `#14384`, and `#14382`
- [Design moq auth serve push/listen flags and relay Kixel embedder API in 0.23](/quest/0.23/auth-serve-push-listen-and-relay-kixel-api.md) - `0.23` successor for `#14439`
