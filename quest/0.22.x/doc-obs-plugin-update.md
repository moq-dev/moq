# [XS] Update doc/bin/obs.md after OBS plugin release

## Goal

`doc/bin/obs.md` accurately documents the thin MoQDock, directly selectable MoQ encoders in OBS Advanced output mode, and the three simplified service properties (`insecure_tls`, `keylog`, `protocol_version`), once a `moq-dev/obs` release containing them ships. Non-goals: editing `doc/bin/obs.md` ahead of a shipped release or changing plugin behavior.

## Plan

- Once the gated `moq-dev/obs` release ships, update `doc/bin/obs.md`:
  - Replace the stale `obs-moq-v0.6.28` install link with the shipped `moq-dev/obs` release link.
  - Replace the old monolithic dock / "8 Mbps Quality profile" description with the thin MoQDock and directly selectable MoQ encoders, explicitly specifying that MoQ encoders appear in OBS **Advanced** output mode.
  - Replace the outdated `## Advanced settings` list with the three simplified service properties using the issue comment's corrected names: `insecure_tls`, `keylog`, and `protocol_version` (not the older names in the issue body).
  - Leave the low-latency encoder-tuning paragraph accurate for the shipped release; note that `moq-dev/obs`'s `strip-obs-encoder-tuning.md` will later require a follow-up update to that paragraph when it ships.
- Verify with `bun run --cwd doc check` and `just check`.

Public API: none. Wire: none.

## Waiting

- moq-dev/obs: a plugin release ships containing the thin MoQDock, direct MoQ encoders, and simplified service properties from moq-dev/obs#97 (check https://github.com/moq-dev/obs/releases).

## Closes

- [#13831](https://github.com/moq-dev/moq/issues/13831)
