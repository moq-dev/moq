# [S] moq-srt's wire byte test holds under load

## Goal

`moq-srt` `server::tests::wire_covers_the_payload_a_connection_carried` passes every run of a
loaded `just check`.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Seen once on 2026-11-29 in an agent's `quest gate just check`; it passed in the two runs after.
Reproduce it under load before changing anything. If it never reproduces after a sustained
loop, record the attempt here and delete the quest.
