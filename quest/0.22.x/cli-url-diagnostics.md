# [S] Redact malformed connection URLs in CLI errors

## Goal

Keep credentials out of parse diagnostics for MoQ and gateway connection URLs, including command line and environment inputs.

## Plan

[The SRT passphrase review](https://github.com/moq-dev/moq/pull/11804) found that Usage echoes the full invalid input before a URL exists for `RedactedUrl`. Reproduced with `moq --connect 'https://example:bad/?jwt=fixture' import ts` and `moq import rtsp --connect 'rtsp://example:bad/live?token=fixture'`. Cover the other gateway URL flags and test the rendered diagnostics. Preserve the flag name and parse reason.
