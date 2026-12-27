# [XS] Update doc/bin/obs.md after next obs-moq release

## Goal

Once the next `obs-moq` release after `obs-moq-v0.6.28` ships `moq-dev/obs#178` and `moq-dev/obs#183`, update `doc/bin/obs.md` to point to that release, summarize the thin dock, the remaining MoQ service settings, and the preserved encoder rate-control behavior + 2s keyframe cap, and link to `moq-dev/obs` for detailed schema, flag, and rate-control reference so `moq-dev/moq` stops drifting from plugin internals.

Non-goals: duplicating full plugin property schemas, migration tables, or per-encoder rate-control matrices inside `moq-dev/moq` (those live in `moq-dev/obs`), or updating `doc/bin/obs.md` before the release ships.

## Plan

Decided 2026-12-27 (maintainer, `/quest-import` of [moq-dev/moq#14635](https://github.com/moq-dev/moq/issues/14635) and [moq-dev/moq#14638](https://github.com/moq-dev/moq/issues/14638)): ✅ combine both issues into one `[XS]` quest in `quest/parked/` waiting on the `obs-moq` release after `obs-moq-v0.6.28` that ships `moq-dev/obs#178` and `moq-dev/obs#183`, keeping `doc/bin/obs.md` a concise summary linked to `moq-dev/obs` (rejected: closing both matching `#13831`).

Current state on `main`: `doc/bin/obs.md` (27 lines) links `obs-moq-v0.6.28` at `doc/bin/obs.md:17`, still references the removed **Keep encoder settings** toggle (`doc/bin/obs.md:12`) and **8 Mbps Quality profile** (`doc/bin/obs.md:23`), implies unconditional bitrate adaptation (`doc/bin/obs.md:12`), and lists removed advanced settings (custom CA, QUIC tuning, WebSocket fallback toggles at `doc/bin/obs.md:27`).

Once the waiting release is published:

- Update the prebuilt release link at `doc/bin/obs.md:17` from `obs-moq-v0.6.28` to the newly published `obs-moq` release tag.
- Remove stale dock UI text (**Keep encoder settings** and **8 Mbps Quality profile**) to match the thin MoQ dock.
- Summarize the preserved encoder rate-control behavior from `moq-dev/obs#183` verified against the released plugin code: the service preserves OBS's selected rate-control mode and custom options, applies the 2s keyframe cap and plain low-latency defaults, advertises `hint.bitrate` / reserves bandwidth / follows MoQ grants only when `rate_control` is empty or `CBR` with a positive `bitrate`, and keeps simulcast priority and drop counting working across every encoder mode.
- Replace the stale **Advanced settings** list with a concise summary of `moq-dev/obs#178`: `moq_service` keeps `insecure_tls`, `keylog`, and `protocol_version` (set via obs-websocket `SetStreamServiceSettings` or `service.json`), MoQ Source keeps `quic_keylog`, and self-signed local relays should use `http://` fingerprint pinning instead of disabling TLS verification.
- Link to `moq-dev/obs` (`README.md` / `plugin/MIGRATE.md` or the released plugin docs) for the detailed settings schema, migration notes, and rate-control reference so `doc/bin/obs.md` stays a high-level overview.
- Validate with `bun run --cwd doc check`.

Public API: none (documentation only). Wire: none.

## Waiting

- moq-dev/obs: publish the next `obs-moq` plugin release after `obs-moq-v0.6.28` shipping `moq-dev/obs#178` and `moq-dev/obs#183` (currently only `ingest-v0.1.0` is published on `moq-dev/obs`, while `doc/bin/obs.md:17` links `obs-moq-v0.6.28` on `moq-dev/moq`). Verify with `gh release list --repo moq-dev/obs` and confirm the release includes both merged PRs.

## Closes

- [#14635](https://github.com/moq-dev/moq/issues/14635)
- [#14638](https://github.com/moq-dev/moq/issues/14638)
