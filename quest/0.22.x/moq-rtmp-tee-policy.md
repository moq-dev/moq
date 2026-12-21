# [M] Support pre-open hang-up detection and leg-isolation policy in moq-rtmp

## Goal

`moq-rtmp` exposes pre-open client hang-up detection on `moq_rtmp::Publish` (so callers can race an upstream dial against client disconnect before `Publish::open`) and gives `Publish::forward` an additive leg-isolation policy (so a failing local import leg does not terminate the remote forward leg, reporting each leg's end separately), without adding a separate tee helper or in-place `Importer` reopen.

## Plan

Imported 2026-12-20 from [#12693](https://github.com/moq-dev/moq/issues/12693).

Decided 2026-12-20 (afk, `/quest-afk`): ✅ expose pre-open client hang-up detection on `moq_rtmp::Publish` and add a leg-isolation policy to `Publish::forward` (keeping existing `Publish::forward` fail-together behavior and signature intact under `phase = "additive"`), dropping in-place `Importer` reopen (rejected: adding a separate tee helper duplicating `Publish::forward`'s read/forward loop; adding in-place `Importer` reopen for timestamp restarts, which adds FLV buffering state for an optional case callers can handle by creating a new importer at the next keyframe).

Steps:
- In `rs/moq-rtmp/src/server.rs`, expose pre-open hang-up detection on `Publish<S>` (reusing the bounded early-read / EOF watch logic from `Publish::watch` so an encoder disconnecting while an upstream dial is in flight wakes the caller immediately, while preserving any bounded early bytes if `Publish::open` is called afterward).
- Add an additive leg-isolation policy for `Publish::forward` (for example, a builder/policy variant or `forward_with` returning structured per-leg outcomes while keeping existing `Publish::forward` coupled by default under `phase = "additive"`): under protect-remote isolation, a local `Importer` error or broadcast refusal/teardown stops only the local leg while keeping the remote `Forward` leg alive until the client or remote ends.
- Add tests covering pre-open client EOF cancelling a pending dial, local import failure preserving the remote leg under protect-remote policy, remote failure still closing the session, and unchanged default `Publish::forward` behavior. Verify `just api-diff --deny rust`.

Public API: additive pre-open hang-up detection on `moq_rtmp::Publish` and additive leg-isolation policy for `Publish::forward`. Wire: none.

## Closes

- [#12693](https://github.com/moq-dev/moq/issues/12693)
