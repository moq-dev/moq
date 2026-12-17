# Reference clips

Two 12-second excerpts the [listening lane](../README.md#listening) publishes, and the click
detector's real-data control (`clients/js/src/clicks.test.ts`). Each is cut from its source, faded
over 20 ms at both ends so a loop's seam is no click, resampled to 48 kHz with soxr, and encoded as
stereo Opus at 160 kbit/s:

```bash
ffmpeg -ss <start> -t 12 -i <source> \
    -af "afade=t=in:d=0.02,afade=t=out:st=11.98:d=0.02,aresample=48000:resampler=soxr" \
    -ac 2 -ar 48000 -c:a libopus -b:a 160k -map_metadata -1 -fflags +bitexact -flags:a +bitexact <clip>.opus
```

| Clip | What | Source, from | License |
| --- | --- | --- | --- |
| `speech.opus` | Conversational speech with natural pauses and sibilants: an interview, from 4.5 s | [A conversation with Randy Olson](https://commons.wikimedia.org/wiki/File:A_conversation_with_Randy_Olson.ogg), U.S. Fish and Wildlife Service, 2011 ([original](https://upload.wikimedia.org/wikipedia/commons/0/0b/A_conversation_with_Randy_Olson.ogg), Vorbis 44.1 kHz stereo, SHA-256 `1d01c0d13ac955a9f466129bf79427bdb9df5d151a2453c7c04cb639c43020f6`) | Public domain: a work of the U.S. federal government |
| `music.opus` | Polyphonic music: an electronic drum kit's transients under organ chords, guitar, and bass, from 45 s | "Funkorama" by Kevin MacLeod ([incompetech.com](https://incompetech.com/music/royalty-free/index.html?isrc=USUAN1100474)), via [Wikimedia Commons](https://commons.wikimedia.org/wiki/File:Funkorama_(ISRC_USUAN1100474).mp3) ([original](https://upload.wikimedia.org/wikipedia/commons/c/cf/Funkorama_%28ISRC_USUAN1100474%29.mp3), MP3 320 kbit/s 44.1 kHz, SHA-256 `6be229815d85a0b99382b944d31098b882702c04ac7ad899e44ab7f8ba89b5ad`) | [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/): "Funkorama" Kevin MacLeod (incompetech.com), Licensed under Creative Commons: By Attribution 3.0 |

`music.opus` is an excerpt, trimmed, faded, resampled, and re-encoded from the original.
