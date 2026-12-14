# [S] Keep returning video alive across a moqsink restart

## Goal

In `moq-gst`, restarting a publisher with staggered video and audio caps preserves the returning video pad even when the last generation drops audio.

## Plan

[The kuic path timer PR](https://github.com/moq-dev/moq/pull/11661) saw `source::imp::session_tests::a_moqsink_restart_keeps_pads_when_caps_arrive_at_different_times` pass and then fail in local `just ci origin/main` on Linux arm64. The fixture uses TCP loopback. At `rs/moq-gst/src/source/imp.rs:6097` the last generation received EOS on video, with "session failed: subscribe to catalog" and "moq: not found".

Reproduce the ordering between retiring the previous publication and subscribing to the next catalog. Trace which generation the subscription targets and fix the race at its source. Keep the assertion that only the removed audio pad ends. Verify with the focused test and the moq-gst session suite.
