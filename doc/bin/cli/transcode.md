---
title: moq transcode
description: Publish an on-demand ABR ladder beside a broadcast
---

# moq transcode

Requires the `transcode` Cargo feature. Publishes `<broadcast>/transcode.hang`, which references the source renditions and adds rungs that are encoded only while someone subscribes:

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang transcode
moq ... transcode --rung 720:2500000 --rung 360:600000 --encoder nvenc --decoder nvdec
moq ... transcode --rung size=720,bitrate=1500000,codec=av1 --rung 360:600000

# HEVC 1080p60 for players that only decode H.264, plus 720p30
moq ... transcode --codec-fallback --rung size=1080,bitrate=8000000,codec=h264 \
    --rung size=720,bitrate=2500000,codec=h264,fps=30

# 1080i with AC-3 to progressive 720p, with AAC and Opus
moq ... transcode --rung 720:2500000 --audio-rung codec=aac --audio-rung codec=opus

# Audio only: no video decoder or encoder is opened
moq ... transcode --no-video-rungs --audio-rung codec=opus,bitrate=32000,layout=mono
```

**Video rungs** (`--rung size:bitrate`, or `size=,bitrate=` with optional `codec=` and `fps=`):

- `size` is the short side, preserving portrait or landscape. Rungs never upscale.
- `codec` is `h264` (the default), `h265` or `av1`. A rung the host can't encode is left out. AV1 encoding, here and in `import capture --codec av1`, needs Linux, with a VA-API GPU that supports it or a Jetson Orin (`v4l2`).
- Smaller rungs always cost less than the source. When one is configured at or above a known source bitrate, all of them are scaled down together, in coarse steps so that small source changes rename nothing, and any left under 32 kb/s is dropped. At the source's size, a rung must undercut a known source bitrate or deinterlace the video. `--codec-fallback` keeps rungs in other codecs at their configured bitrate, up to the source's size, and ranks them below the source.
- `fps` caps the frame rate by dividing it evenly (60 to 30, 50 to 25). The rung is left out while the source catalog declares no frame rate. Over MPEG-TS, H.264 and H.265 declare one only with their fixed-rate flag set (`hrd=1` in x265), and interlaced H.264 never does. RTMP can also declare one in its metadata.

**Audio rungs** (`--audio-rung codec=opus|aac`, optional `bitrate=` and `layout=mono|stereo`) decode AAC, Opus, AC-3 and E-AC-3 without FFmpeg. Audio wider than stereo is downmixed. A source already in the requested codec serves the target itself, unless it misses the requested layout or bitrate. HLS on Safari and RTMP need `codec=aac`, WebRTC needs `codec=opus`, and none is added by default.

**Deinterlacing** (`--deinterlace auto|off|always`) runs once before scaling and keeps one frame per source frame, so 1080i at 60 fields per second becomes 30 fps without an `fps` cap. Use `always` for combed video marked progressive. On Linux, interlaced H.264 needs NVDEC.

**Startup and GPU sessions**:

- `--encoder-sessions N` caps concurrent encoder sessions on shared GPUs.
- `--encoder-warm` keeps every video rung's encoder open while nobody watches it, so viewers rarely wait for one to open. Each holds an idle hardware session, so leave room on the GPU for every rung plus one. It conflicts with `--encoder-sessions`.
- `--decoder-pool N` keeps up to N idle NVDEC decoders for H.264 and H.265 sources to reuse. Each allocates GPU buffers for coded pictures up to 1920x1088, whatever its stream's size: over 60 MB. Portrait 1080x1920 and larger streams bypass the pool and open their own decoder, and other decoders ignore it.

Use `--output <path>` to override the `<broadcast>/transcode.hang` output name, `--no-thumbnail` to omit thumbnails, `--frames <native|cpu>` to control GPU/CPU frame transfer, and `--vaapi-device` / `--v4l2-encoder` / `--v4l2-decoder` to pin Linux devices.

To serve the result from a gateway, name the transcoded broadcast. Its references to the source play as long as the session can read the source too:

```bash
moq ... --broadcast cam.hang/transcode.hang export hls --hls-listen 0.0.0.0:8080
# http://localhost:8080/cam.hang/transcode.hang/master.m3u8
```
