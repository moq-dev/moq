# [M] Fix Media Foundation H.264 exceeding bitrate cap on dual-GPU Windows hosts

## Goal

`moq-video`'s Windows Media Foundation H.264 encoder honors configured bitrate caps (`quality_under_a_cap` stays within the 2 Mbit/s ceiling instead of overshooting to ~6 Mbit/s) on dual-GPU Windows hosts (Intel iGPU + RTX 5060 Ti).

Non-goals: breaking public `moq-video` APIs or weakening `quality_under_a_cap`'s assertions.

## Plan

Tracked in [moq-dev/moq#10334](https://github.com/moq-dev/moq/issues/10334).

The encoder now names the MFT it opened in its `opened encoder` log and in
`Applied::controls`, and `quality_under_a_cap` prints it. Measured on the
`windows` host (RTX 5060 Ti driver as of 2026-12-16, Intel Graphics), 640x360p30:

- With no adapter LUID, `MFTEnum2` lists NVIDIA's MFT first and the encoder
  takes the first that activates. When the issue was filed, NVIDIA's
  `ActivateObject` failed with `0x8000FFFF`
  ([moq-dev/moq#11893](https://github.com/moq-dev/moq/pull/11893)), so Intel's
  Quick Sync MFT encoded. An export on the iGPU still selects Intel's.
- Neither MFT lists any `AVEncCommonRateControlMode` values, so both run CBR at
  the cap. NVIDIA supports a QP floor; Intel supports none.
- **Intel Quick Sync H.264 MFT** (the issue's 6 Mbit/s): fed system-memory NV12,
  CBR with the 3-frame HRD buffer codes every noise frame at exactly the buffer
  rounded to whole KB (17,000 B at 2 frames, 25,000 B at 3, 33,000 B at 4): real
  slice data, no padding, a sustained 2-4x overshoot that never recovers. With
  6 or more frames of buffer it converges (busy 1.89 Mbit/s) but the waking
  scene peaks at 2.29 Mbit/s. Fed D3D11 textures on its own adapter it does not
  lock up but settles at 2.18 Mbit/s mean, 2.37 Mbit/s peak. With its own buffer
  it ignores `set_bitrate` (2.22 Mbit/s after a cut to 1 Mbit/s). Peak-constrained
  VBR (accepted though unlisted) peaks the waking scene at 2.31-3.68 Mbit/s. No
  setting tried meets the test's cap plus 3 frames.
- **NVIDIA H.264 MFT** (selected now): calm, busy, and waking pass (busy 1.95
  Mbit/s mean, 2.06 peak). It fails only the cut: after `set_bitrate` from 2 to
  1 Mbit/s the busiest second carries 1,101,248 bits against 1,100,000 (cap plus
  3 frames at the new rate). `IsModifiable(AVEncCommonBufferSize)` is never
  `S_OK`, and a forced `SetValue` mid-stream succeeds but changes nothing, so
  the 25,000-byte buffer from the 2 Mbit/s open stays, which allows up to 1.2
  Mbit/s. Opened at 1 Mbit/s directly it peaks at 1.004 Mbit/s.
  Peak-constrained VBR on NVIDIA ignores `set_bitrate` entirely.

Microsoft documents `AVEncCommonBufferSize` in bytes for H.264, which is what
`buffer_bytes` sends.

## Hosts

- windows - requires a Windows GPU host with Media Foundation hardware H.264 MFTs

## Waiting

- Maintainer: NVIDIA's H.264 MFT accepts but ignores a mid-stream `AVEncCommonBufferSize`, so after a cut from 2 to 1 Mbit/s its busiest second runs 1,101,248 bits, past `quality_under_a_cap`'s cap plus 3 new-rate frames (1,100,000) but within the 3-frame buffer it opened with (1,200,000). How should a cut the MFT's buffer cannot follow be held?
  - Bound it by the kept buffer (Recommended) - report in `Applied` that the buffer stays at its opening size, and have the test allow the new cap plus the opening buffer for an MFT whose buffer `IsModifiable` refuses, as `set_rate`'s comment already promises; bursts after a deep cut can reach the opening buffer
  - Restart the stream on such a cut - drain, resize the buffer, and restart, which holds the strict bound but spends a keyframe exactly when the network is congested
  - Lower the mean by the stale buffer's excess - holds the strict bound without a keyframe but starves deep cuts (2 to 0.2 Mbit/s would leave about 20 kbit/s)
- Maintainer: Intel's Quick Sync H.264 MFT (used when NVIDIA's fails to activate, as when moq-dev/moq#10334 was filed, or on an iGPU export) meets no tried configuration of `quality_under_a_cap`: system-memory input in CBR with the 3-frame buffer locks every busy frame at the buffer size (6 Mbit/s at a 2 Mbit/s cap); texture input settles 9% over the cap and peaks at cap plus 5.6 frames; its own buffer ignores `set_bitrate`. What should the encoder do with it?
  - Upload CPU frames to a texture on the MFT's adapter (Recommended) - removes the 6 Mbit/s lockup on any MFT whose system-memory path misbehaves, matching what capture already feeds it; Intel's remaining ~9% overshoot is filed as a driver limit, and `quality_under_a_cap` keeps testing the first MFT that activates (NVIDIA's on this host)
  - Rank Intel's MFT below other encoders for CPU input - avoids it on dual-GPU and falls back to software on Intel-only hosts, keyed on the MFT's vendor
  - Accept Intel's MFT as is and document it - leaves the 3x lockup for CPU-input encodes on Intel

## Related

- [The Windows GPU tests run on a real GPU](/quest/0.22.x/windows-gpu-tests.md) - broader Windows GPU test suite enablement

## Closes

- [#10334](https://github.com/moq-dev/moq/issues/10334)
