# [S] moqsink posts an ERROR for every failed first connect

## Goal

`moqsink` posts a bus ERROR whenever its first connect fails, so
`a_failed_first_connect_errors_without_retrying`
(`rs/moq-gst/tests/element.rs:1558`) passes reliably under a loaded merge
queue. Non-goals: raising the test's 30 s wait or adding retries.

## Plan

Seen in merge-queue run
[48591963285](https://github.com/moq-dev/moq/actions/runs/48591963285)
(job 149314058465) on
[moq-dev/moq#11238](https://github.com/moq-dev/moq/pull/11238), which touches
only moq-audio tests (moq-gst depends on moq-audio). The sink dialed, the
connect failed (`qmux connect failed: unexpected end of file`), and no ERROR
reached the bus within 30 s: `a failed first connect must post an ERROR`.
Locally it passes 5 of 5 in about 0.03 s. Culprit candidate:
[moq-dev/moq#8478](https://github.com/moq-dev/moq/pull/8478), which made a
first dial fail fast.

- Reproduce first: slow the code under test (pin the test to one core with
  `taskset`, or inject a delay between the reconnect loop closing its phase and
  the sink's monitor reading it) rather than loading the host.
- Leads: every silent `return` in the sink's session monitor
  (`rs/moq-gst/src/sink/session.rs`). The state arm returns without a word
  when `monitor.state().phase` is not `Closed { failure: Some(_) }` as the
  loop's end reaches it (around line 505). The `send_bandwidth`,
  `recv_bandwidth`, and `connection_stats.presence_changed()` arms each return
  on a closed channel (around lines 528-538), so if one closes before the
  biased state arm sees the failure, the monitor ends with nothing posted.
  Also check `publish_finished`'s "discarding a message from a replaced
  publication" path in `rs/moq-gst/src/sink/imp.rs`. Ruled out: a dial failing
  before the first generation exists, since `start_session` installs it before
  `ReadyToPaused` calls `mark_registered` and `forward` waits for registration.
- Fix whichever drops the ERROR in moq-gst itself: a failed first connect is
  reported however the threads interleave. Keep the test's assertions (ERROR
  posted, status `Failed`, ERROR after watchers read `Failed`, no redial).

Public API: none. Wire: none.
