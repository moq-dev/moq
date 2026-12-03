# [S] Return a closable handle for room metadata publication

## Goal

A caller can publish and stop serving room metadata independently on a live
broadcast, just as it can close the handle returned by `Metadata.consume`.

## Plan

Make `@moq/room`'s `Metadata.serve(broadcast, { user, preview })` own its
cleanup and return a handle with `close()`. Migrate `Local` to register the
handle with its effect. Verify that closing the handle stops the two snapshot
tracks and removes their catalog entries while preserving other catalog
metadata. Update the public API report and the package's publishing docs.
[Maintainer decision](https://github.com/moq-dev/moq/pull/10380#issuecomment-7362170249)
