# SRT selectable AES key length and listener minimum enforcement

## Goal

`moq-srt` and `moq-cli` let encrypted SRT callers choose AES-128, AES-192, or AES-256 (`pbkeylen=16|24|32`, default AES-128, instead of being pinned to AES-128) and let encrypted listeners enforce a minimum AES key length during the handshake instead of admitting any caller key size.

## Plan

Split into two independently landable quests from [moq-dev/moq#12395](https://github.com/moq-dev/moq/issues/12395) so caller key-size selection lands immediately without blocking on upstream `kodecs-srt` listener handshake enforcement ([moq-dev/kodecs#359](https://github.com/moq-dev/kodecs/issues/359)).
