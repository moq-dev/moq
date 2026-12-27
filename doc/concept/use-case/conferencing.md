---
title: MoQ vs WebRTC
description: How MoQ compares with WebRTC for real-time conferencing
---

# MoQ vs WebRTC

WebRTC is the integrated real-time communications stack browsers ship, so it
is what conferencing uses in a tab. It is less dominant than it looks: Zoom, Teams,
and Discord run custom RTP stacks in their native apps and keep WebRTC for
browser compatibility, and the one vendor that controls `libwebrtc` gets its
features first.

For a staged move from LiveKit or WebRTC, see the [LiveKit and WebRTC migration
guide](/migrate/livekit).

## What MoQ offers

- **Publish and subscribe on one session.** Each source is a broadcast, such as `participant/camera.hang` and `participant/screen.hang`, under the participant's shared announcement prefix. Give siblings a shared [clock](/concept/hang#catalog) so consumers can align them by wall time. No SDP offer/answer, no renegotiation when someone joins.
- **Latency you choose.** WebRTC decides when to drop. A MoQ subscriber sets its own budget per track, so audio can be near-lossless at 500 ms while video stays at the live edge.
- **Scale from the same relay.** A relay that serves a two-person call also serves a ten-thousand-viewer webinar. There is no SFU/CDN split.
- **Full pipeline control in the browser.** WebCodecs frames and `AudioData` samples are yours: render to a texture, run a model, apply effects.
- **No STUN/TURN.** Clients dial the relay over WebTransport like any HTTPS server.

## Interop

WebRTC clients still fit. The [WebRTC gateway](/bin/webrtc) accepts WHIP
publishers and serves WHEP players, bridging them into the same broadcasts the
MoQ clients use.

## How to build it

- **Browser room**: use [`@moq/room`](/lib/js/room) for participant discovery, local camera/mic/screen publishing, remote players, and chat (working example, without chat: [`demo/web/src/meet.ts`](https://github.com/moq-dev/moq/blob/main/demo/web/src/meet.ts)).
- **Access control**: mint per-room JWTs with `claims(room, identity)` so each participant publishes only under their own prefix and subscribes to the room ([Authentication](/guide/auth)).
- **Codecs & ABR**: see [Media & latency](/guide/media) for simulcast and browser codec defaults.
