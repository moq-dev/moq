# Publishers

An encoder's side of an RTMP connection, handshake included, that `fuzz::seeds()` embeds as
`rtmp_publish` seeds. Both are pinned here, not taken from `kodecs-rtmp`'s corpus, so a
change there never silently drops a seed: `fuzz::tests::seeds_are_accepted` fails instead.

| File | Publisher |
| --- | --- |
| `ffmpeg.bin` | `ffmpeg -f flv rtmp://…` publishing H.264 and AAC, recorded by a TCP proxy (`kodecs-rtmp` 0.4.0's `ffmpeg-publisher.bin`) |
| `enhanced.bin` | `kodecs-rtmp` 0.4.0's scripted client: it advertises Enhanced RTMP, limits bandwidth, publishes a frame, and closes its stream with `closeStream` |

To re-record, keep each capture short (half a second of a 64x48 test pattern is enough) and
check that `seeds_are_accepted` still passes.
