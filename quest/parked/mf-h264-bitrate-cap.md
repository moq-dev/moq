# [M] Fix Media Foundation H.264 exceeding bitrate cap on dual-GPU Windows hosts

## Goal

`moq-video`'s Windows Media Foundation H.264 encoder honors configured bitrate caps (`quality_under_a_cap` stays within the 2 Mbit/s ceiling instead of overshooting to ~6 Mbit/s) on dual-GPU Windows hosts (Intel iGPU + RTX 5060 Ti).

Non-goals: breaking public `moq-video` APIs or weakening `quality_under_a_cap`'s assertions.

## Plan

Tracked in [moq-dev/moq#10334](https://github.com/moq-dev/moq/issues/10334).

The encoder names the MFT it opened in its `opened encoder` log, in
`Applied::controls`, and in an activation failure, and `quality_under_a_cap`
prints the encoder each scene measures
([moq-dev/moq#12262](https://github.com/moq-dev/moq/pull/12262)). The test's
bounds stay as they were, so it fails on the `windows` host until both MFTs
below hold the cap.

NVIDIA's MFTs, which the `windows` host enumerates first (NVIDIA driver
32.0.16.2114, 2026-12-16), hold every scene's cap with HEVC (1,057,992 bits in
the busiest second after the cut). H.264 holds every scene but the cut. Its
`IsModifiable(AVEncCommonBufferSize)` is not `S_OK`, yet a mid-stream
`SetValue` of it succeeds and is ignored: per-frame sizes stay byte-identical.
After `set_bitrate` from 2 to 1 Mbit/s the stream keeps the 25,000-byte buffer
it started with, so its busiest second carries 1,101,248 bits against the
test's 1,100,000 (1,023,200 mean). Opened directly at 1 Mbit/s it peaks at
1.004 Mbit/s. Bounding a cut by the starting buffer was rejected as weakening
the test, and restarting the stream on each cut spends a keyframe while
congested and breaks `Backend::set_bitrate`'s no-IDR contract.

Intel's Quick Sync H.264 MFT overshoots further, measured on the `windows` host
(Intel Graphics driver 32.0.101.9033 beside an RTX 5060 Ti on 32.0.16.2114,
2026-12-16) at 640x360p30, reproducible with `quality_under_a_cap`'s scenes on
an encoder whose `Config::adapter_luid` names the Intel adapter:

- It encodes when NVIDIA's MFT fails to activate (as with `0x8000FFFF` when
  moq-dev/moq#10334 was filed, see
  [moq-dev/moq#11893](https://github.com/moq-dev/moq/pull/11893)) or when an
  export pins the iGPU. It lists no rate control modes (so CBR) and no QP
  floor, and says its buffer can change mid-stream.
- A stream that starts on noise, under CBR with the 3-frame HRD buffer, codes
  every frame at exactly the buffer rounded to whole KB (17,000 B at 2 frames,
  25,000 B at 3, 33,000 B at 4): real slice data, no padding, 6 Mbit/s at a
  2 Mbit/s cap, and the same 6 Mbit/s after a cut to 1 Mbit/s. It never
  recovers. The same happens with the frames uploaded to NV12 textures on its
  own adapter, so the input memory is not the cause. A still scene turning to
  noise does not lock up (2.08 Mbit/s mean, 2.18 Mbit/s peak).
- No setting tried meets the test: 6 or more buffer frames converge (busy 1.89
  Mbit/s) but the waking scene peaks at 2.29 Mbit/s; its own buffer ignores
  `set_bitrate`; peak-constrained VBR (accepted though unlisted) peaks the
  waking scene at 2.31-3.68 Mbit/s.

The encoder keeps using Intel's MFT (AFK (unsure) in
[moq-dev/moq#12262](https://github.com/moq-dev/moq/pull/12262); rejected:
ranking it below other hardware MFTs, refusing it for software): the fault is
in Intel's rate control, only a stream starting on noise triggers it, and a
pinned iGPU export needs this MFT.

Microsoft documents `AVEncCommonBufferSize` in bytes for H.264, which is what
`buffer_bytes` sends.

## Hosts

- windows - requires a Windows GPU host with Media Foundation hardware H.264 MFTs

## Waiting

- Maintainer (action): approve reporting Intel's lockup and NVIDIA's ignored mid-stream buffer resize to their vendors (posting outside our orgs needs your approval, so nothing is filed yet). An agent drafts each report from the measurements above, prefilled in Chrome for you to review and submit; verify by linking the filed reports here.
- Intel: a Quick Sync H.264 driver whose rate control holds the cap on a stream that starts on noise; check by rerunning `quality_under_a_cap` pinned to the Intel adapter on a newer Intel Graphics driver.
- NVIDIA: an H.264 MFT driver that applies a mid-stream `AVEncCommonBufferSize`, or reports it modifiable and resizes; check by rerunning `quality_under_a_cap`'s cut on a newer NVIDIA driver.

## Related

- [The Windows GPU tests run on a real GPU](/quest/0.22.x/windows-gpu-tests.md) - broader Windows GPU test suite enablement

## Closes

- [#10334](https://github.com/moq-dev/moq/issues/10334)
