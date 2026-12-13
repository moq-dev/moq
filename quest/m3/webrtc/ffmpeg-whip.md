# [M] FFmpeg's WHIP muxer publishes to a moq-webrtc server

## Goal

`ffmpeg -f whip` (FFmpeg 9) publishes audio and video to a `moq-webrtc` WHIP server: ICE completes, DTLS connects, and the broadcast plays. Today str0m never sees a check succeed, because moq-webrtc drops every datagram FFmpeg sends after its first STUN request, and FFmpeg gives up after its 5 s DTLS timeout.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3 under this epic, since FFmpeg is a mainstream WHIP client (rejected: close as str0m's problem).

Evidence: `Receive::new` fails on FFmpeg's 52-byte datagrams in `rs/moq-webrtc/src/ice/agent.rs` (`dropped unrecognized datagram`). 52 bytes fits a STUN header plus only `MESSAGE-INTEGRITY` and `FINGERPRINT`, so they are probably binding responses or requests carrying fewer attributes than str0m requires. FFmpeg offers `a=setup:passive`, Opus, H.264 baseline, BUNDLE, and `rtcp-mux`, and `-whip_flags dtls_active` doesn't help. moq-webrtc's own `Client::publish` connects fine. The issue has the reproduce command.

Steps:
- Decode the dropped datagrams to find which attribute or check str0m rejects.
- If moq-webrtc's boundary can handle it (as the epic prefers), fix it there. If it needs a str0m change, write the report for [upstream reports](/quest/m4/upstream-reports.md), which the maintainer approves before filing, and leave a `## Waiting` item here.
- Add an FFmpeg WHIP publish to an automated test (FFmpeg is in the dev shell) so the interop stays covered.

Public API: none. Wire: none.

## Closes

- [#10472](https://github.com/moq-dev/moq/issues/10472)

## Related

- [Browser WHIP and WHEP round trip](/quest/0.22.x/whip-whep-browser.md) - the browser counterpart of this interop test
