# [S] The moq-audio plugin host reports its own crash

## Goal

A plugin that crashes inside `moq-audio-plugin-host` shows as a crash, not as
"the plugin kept missing its 20 ms deadline", even when the system takes long
to finish the crash (a `systemd-coredump` or crash-reporter dump). The stage,
its reader, and the deadline stay as they are.

## Plan

Found in [moq-dev/moq#11238](https://github.com/moq-dev/moq/pull/11238),
which made the crash test deterministic. On a host whose `core_pattern` pipes
to `systemd-coredump`, an aborting host keeps its pipes open 50 ms or more
while the dump is written, so a running source misses five blocks and the
stage reports the deadline first, then kills the host. Neither stage-side probe
can tell: `try_wait()` sees no exit until the dump ends, and a SIGKILL that
lands during the dump replaces the exit status (SIGABRT reads as SIGKILL,
checked with a probe).

- `serve()` on unix, after `protocol_output()`, installs SIGSEGV, SIGABRT,
  SIGBUS, SIGILL, and SIGFPE handlers on a `sigaltstack`. Each makes one
  `write(2)` of a static pre-encoded `Response::Failed` frame ("the plugin
  crashed" plus the signal's name) to the protocol fd, then restores `SIG_DFL`
  and re-raises, so the dump and exit status are unchanged.
- The frame lands before the dump starts, so the existing first-report-wins
  latch in `Link::report` picks it with no stage or reader change. A reader
  starved for five blocks still reports the deadline, which is then true from
  the stage's side.
- Known limits to note, not fix: a plugin may replace the handlers, and a
  plugin thread crashing while the host writes a `Processed` frame larger
  than `PIPE_BUF` corrupts the stream (the reader then reports a read error).
- `a_crashed_plugin_is_bypassed_and_reported` asserts the handler's message,
  and a variant feeds blocks while the host dies to show the crash still wins.
- Windows (an unhandled-exception filter) is a separate follow-up if wanted.

Public API: none. Wire: the host-to-chain pipe protocol is unversioned and
ships with the host binary at the same version; no new message type.
