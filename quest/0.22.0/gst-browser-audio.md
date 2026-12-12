# [M] moqsrc plays a browser publisher's audio

## Goal

`moqsrc`'s `audio_0` pad pushes buffers for a broadcast published by `@moq/publish` in a browser,
as it does for the interop lane's native publishers, fixed at whichever side drops them.

## Plan

Found on [moq-dev/moq#11082](https://github.com/moq-dev/moq/pull/11082), which made the smoke
`gst` cell link `video_0` by name. Before that, a bare `moqsrc ! filesink` linked whichever pad
appeared first, and every run where a browser publisher's audio pad won failed the cell, the
intermittent `js-* -> gst` failures in scheduled Smoke since 2026-12-07.

Reproduce locally from `test/smoke` (Linux, Docker or Podman, and a system GStreamer, since the
published moq-gst 0.22.3 plugin does not load against the smoke flake's GStreamer): put
`/usr/bin/gst-launch-1.0` and `/usr/bin/gst-inspect-1.0` first on `PATH` inside
`nix develop ./test/smoke`, point `RELAY_BIN`/`CLI_BIN` at `clients/docker/`, and change the
cell's pipeline to `moqsrc name=src ... src.video_0 ! fakesink src.audio_0 ! filesink ...`. Then
`./smoke.sh --publishers js-web,js-esbuild,js-jsdelivr --subscribers gst --timeout 30` failed
every cell in 2 of 2 runs (`src.audio_0 ! filesink` alone: 6 of 6), and `max-delay=5000` (what
the interop audio cell sets) did not help. With `RUST_LOG=debug`, moqsrc subscribed to `audio`
and never cancelled it, and the publisher logged `publish ok ... track=audio`.

First decide which side drops the audio: read the browser's `audio` track with another
subscriber (the `moq` CLI or Python) and check that its frames arrive. If they do, the bug is
in moqsrc's audio path for the browser's Opus rendition (its catalog config, such as `warmup` or
the description); fix it there with an element test using that catalog. If they don't, fix
`@moq/publish`. Then add an audio check to the smoke `gst` cell so the lane covers it.

Public API: none. Wire: none.
