# [S] Run native audio tests in long worktree paths

## Goal

Native audio rows start their private PulseAudio sink in a T3 worktree without
a manual `HARNESS_RUNS` override.

## Plan

[Recovery measurements](https://github.com/moq-dev/moq/pull/11796) voided both
native rows before playback because the default run directory under a T3
worktree made `pulse-1/p/s` exceed Linux's 107-byte socket path limit.
`HARNESS_RUNS=/tmp` let the same runs start. Keep the run artifacts in the
checkout and give the private socket a short, per-run path with automatic
cleanup. Exercise a long checkout path and concurrent private sinks.
