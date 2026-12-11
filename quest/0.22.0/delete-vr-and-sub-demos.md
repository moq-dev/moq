# [XS] Delete stale demo/vr and demo/sub directories

## Goal

Remove `demo/vr` (along with its `test/vr` harness, `package.json` workspace entry, `three` dependency in `bun.lock`, and `just vr` module) and `demo/sub` (along with `just sub`), leaving `demo/carla`, `demo/boy` (`rs/moq-boy`), `demo/web`, `demo/pub`, and `demo/relay` intact.

Non-goals: removing `demo/carla` or `rs/moq-boy` / `demo/boy`; removing VR/spherical/ambisonic metadata fields from `hang` or `moq-mux`.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` feature audit): ✅ delete `demo/vr` and `demo/sub` only while keeping `demo/carla` and `rs/moq-boy` + `demo/boy` in-repo for API design signal (rejected: deleting `demo/carla` or `moq-boy`; extracting demos to separate repos; keeping `demo/vr` and `demo/sub`). Duplicate `pronto/carla` in `moq.pro` is tracked separately in [moq-dev/moq.pro#6137](https://github.com/moq-dev/moq.pro/issues/6137).

Steps:
- Delete `demo/vr/`, `test/vr/`, and `test/interop/clients/js/vr.ts`, and remove `demo/vr` from root `package.json` workspaces (regenerating `bun.lock` to drop `three` and `@types/three`).
- Delete `demo/sub/` (a 15-line `gst-launch-1.0` stub; ensure `doc/bin/gstreamer.md` already covers subscribing with `gst-launch-1.0`).
- Remove `mod sub 'demo/sub'` and `mod vr 'demo/vr'` from `justfile`, the `vr` recipe from `test/justfile` and `test/README.md`, and the `demo/vr` / `demo/sub` references in `doc/bin/demo.md`, `doc/setup/examples.md`, `doc/setup/dev.md` (`just sub gst bbb`), `demo/justfile`, and any workflow or script referencing `test/vr` or `demo/vr`.
- Run `just check` and verify `bun install --frozen-lockfile` succeeds cleanly.

Public API: none. Wire: none.
