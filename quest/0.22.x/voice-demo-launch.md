# [XS] Launch and promote the self-hosted Voice AI demo

## Goal

The hosted Voice AI demo is live on `moq.pro`, backed by the self-hosted `demo/voice/` worker from [moq-dev/moq#11333](https://github.com/moq-dev/moq/pull/11333), both `demo/voice/README.md` and the root `README.md` link the new hosted demo URL, and the maintainer has tried it end to end and promoted it.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11978](https://github.com/moq-dev/moq/issues/11978)):
- ✅ Fold `#11978` into this quest and retarget away from `moq.dev/voice` and `moq-dev/moq.dev#348` to the new hosted Voice AI demo on `moq.pro` (rejected: deleting `voice-demo-launch.md`; leaving as-is).

Steps once the hosted `moq.pro` Voice AI demo is live:
- Run `just voice venv` and `just voice service-install` on the always-on demo host, write `~/.config/moq/voice.env` (relay `MOQ_URL` with a token granting publish on `voice/` and subscribe on `viewer/voice/`, plus Deepgram, OpenAI, and Cartesia keys), then `just voice service-enable`.
- Verify `voice/status` publishes on the hosted relay and the hosted Voice AI demo page on `moq.pro` completes a call end to end.
- Update `demo/voice/README.md` (currently line 110 still says `moq.dev`'s `/voice` page) to reference the live `moq.pro` hosted demo URL (without linking any private repository in public docs).
- Restore the root `README.md` (`## Try It Live`, lines 25-31, removed in [moq-dev/moq#11330](https://github.com/moq-dev/moq/pull/11330)) hosted-demo bullet pointing at the new `moq.pro` Voice AI URL, and update line 25's intro wording if needed so it does not claim every listed demo lives under `moq.dev/demo`.

## Waiting

- Maintainer (action): deploy the worker on the demo host with live provider keys (keys and host access are the maintainer's), bring the hosted Voice AI demo live on `moq.pro`, try a call end to end, and promote it; verify by a completed call showing transcripts and the `voice.json` timeline at the live `moq.pro` URL.

## Closes

- [#11978](https://github.com/moq-dev/moq/issues/11978)
