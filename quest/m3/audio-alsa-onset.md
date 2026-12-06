# [M] Clean ALSA playback onset

## Goal

ALSA playback over PulseAudio starts without restarting output and without
audible clicks right after onset or after a switch.

## Plan

- From [moq-dev/moq#6676](https://github.com/moq-dev/moq/pull/6676): a
  transient EIO from `snd_pcm_avail_delay` counts toward `ERROR_LIMIT`
  (`rs/moq-audio/src/playback/driver.rs`) and restarts output; the first
  callbacks then stall about 1.5 s. Don't count the first EIO before the sink's
  first successful callback toward the limit; a repeat before then, and every
  EIO after, still counts, so a sink that never starts still rebuilds.
- Size the sink prefill below the target so a fresh sink lands on it, which
  should remove the onset clicks. Re-measure both before and after.
- Folded 2026-12-02 from [moq-dev/moq#10440](https://github.com/moq-dev/moq/issues/10440):
  the Linux native playback test (`test/native-play/play.py`) intermittently
  misses its 1,495 ms deadline to hear 440 Hz after publisher B exits when the
  ALSA output restarts after unclassified backend errors (440 Hz energy shares
  0.238, 0.741, 0.454 across three 400 ms windows vs 0.8 threshold, despite
  opening the fallback rendition 118 ms after offline). Reproduces on
  `19d351098a` by pinning the harness to one core and sending six 45 ms
  `SIGSTOP`/`SIGCONT` pauses spaced 165 ms apart to the player just before
  terminating publisher B; investigate device recovery and captured PCM on
  switch as well as onset.

## Hosts

- linux - ALSA over PulseAudio and the native-play repro need Linux audio

## Closes

- [#10440](https://github.com/moq-dev/moq/issues/10440)
