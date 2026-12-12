# [XS] Launch and promote the self-hosted Voice AI demo

## Goal

`moq.dev/voice` is live again, backed by the self-hosted `demo/voice/` worker from [moq-dev/moq#11333](https://github.com/moq-dev/moq/pull/11333), and the maintainer has tried it end to end and promoted it.

## Plan

- Run `just voice venv` and `just voice service-install` on the always-on demo host, write `~/.config/moq/voice.env` (relay `MOQ_URL` with a token granting publish on `voice/` and subscribe on `viewer/voice/`, plus Deepgram, OpenAI, and Cartesia keys), then `just voice service-enable`.
- Verify `voice/status` publishes on the hosted relay, then land [moq-dev/moq.dev#348](https://github.com/moq-dev/moq.dev/pull/348) to restore the `/voice` page.
- Once the page is live, restore the README's hosted-demo bullet (removed in [moq-dev/moq#11330](https://github.com/moq-dev/moq/pull/11330)): `- **[Voice AI](https://moq.dev/voice)**: talk to a Pipecat voice agent over MoQ with faster-than-real-time TTS bursts, instant barge-in, and live transcripts (no WebRTC).`

## Waiting

- Maintainer (action): deploy the worker on the demo host with live provider keys (keys and host access are the maintainer's), land moq-dev/moq.dev#348, try a call at moq.dev/voice, and promote it; verify by a completed call showing transcripts and the `voice.json` timeline.
- moq-dev/moq.dev: [moq-dev/moq.dev#348](https://github.com/moq-dev/moq.dev/pull/348) restores the `/voice` page; check that it has merged.
