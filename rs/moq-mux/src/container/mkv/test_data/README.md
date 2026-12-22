# WebM fixture

`opus.webm` is 0.1 seconds of generated 440 Hz mono audio at 48 kHz,
encoded as six Opus packets in a live WebM Segment with unknown size.
It was generated with ffmpeg 9.0.2:

```sh
ffmpeg -f lavfi -i sine=frequency=440:sample_rate=48000 -t 0.1 \
  -c:a libopus -f webm -live 1 -map_metadata -1 -fflags +bitexact opus.webm
```

The importer test checks constructor and streaming error propagation,
then reads all six emitted frames across one-byte and larger chunk boundaries.

# Variable-frame-rate fixture

`vfr.mkv` is one second of generated 64x64 H.264 video at uneven intervals, whose
`BlockGroup`s hold a `BlockDuration` and `ReferenceBlock` after their `Block`.
It was generated with ffmpeg 9.0.2:

```sh
ffmpeg -f lavfi -i testsrc2=s=64x64:r=30:d=1 \
  -vf "select='not(mod(n,3))+not(mod(n,5))'" -fps_mode vfr \
  -c:v libx264 -g 6 -bf 1 -map_metadata -1 -fflags +bitexact -flags:v +bitexact vfr.mp4
ffmpeg -i vfr.mp4 -c copy -map_metadata -1 -fflags +bitexact vfr.mkv
```
