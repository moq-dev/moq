---
title: Audio jitter
description: How MoQ players size the playout buffer and recover from audio stalls
---

# Audio jitter

Network packets arrive in bursts. Playing audio the instant it arrives causes gaps on the first hiccup, so a player buffers slightly behind the live edge.

## Automatic delay

By default (`delay="auto"` on [`<moq-watch>`](/lib/js/watch) and `--delay auto` on [`moq play`](/bin/cli/play)), the player measures how unevenly frames arrive and sizes the buffer automatically, up to 10 seconds. It grows quickly when jitter spikes and shrinks gradually once the path settles.

Set a fixed duration instead (for example `delay="300ms"`) when you want a predictable ceiling, or `delay="instant"` on `<moq-watch>` to paint video immediately with no audio.

When several live broadcasts share a [playback timeline](/lib/js/watch#playing-in-step) on one page,
each player still estimates jitter from its own arrivals. The timeline adds the difference between
the sources' capture and arrival times so that the players show the same capture instant.

## Catching up after a stall

When a network stall delays audio:

- Video shows each late frame as it arrives and stays live.
- Audio slows down slightly when its buffer runs low, then speeds back up (within 10% of real time) once packets recover so it catches back up without cutting words.
- If audio trails the clock by more than `stretch` (200 ms by default), it skips back onto the clock instead of accumulating seconds of lag. Set `stretch="0"` to disable time-stretching and play audio unaltered (skipping late packets, filling underruns with silence).
- Declared silences (such as a muted microphone or voice-activity pause) play as comfort noise rather than counting as stalls.

Contributors implementing the cross-language estimator can find the normative algorithm and conformance corpus in [`doc/concept/audio-jitter/SPEC.md`](https://github.com/moq-dev/moq/blob/main/doc/concept/audio-jitter/SPEC.md).
