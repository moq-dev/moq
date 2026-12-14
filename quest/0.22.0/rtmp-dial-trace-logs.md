# [XS] Omit event fields from outbound RTMP traces

## Goal

Keep remote-controlled strings and media bytes out of ignored-event traces during RTMP pull and forward.

## Plan

- In `rs/moq-rtmp/src/dial.rs`, log only static `ClientSessionEvent` kind names in the pull and forward loops. Both currently debug-print entire events, including remote command names.
- Capture trace output with a distinctive command name and check that the event kind remains visible and the name does not.

Found during [server trace review](https://github.com/moq-dev/moq/pull/11662).
