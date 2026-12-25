# [S] Synchronize moq-cli grant export test on export output

## Goal

`export_and_play_warn_about_feedback_and_keep_reading` in `rs/moq-cli/src/integration/grant.rs` synchronizes publishing on actual export output bytes rather than the feedback warning log, so a stalled viewer cannot join late at group 2 while keeping the half-clip assertion intact.

Non-goals: loosening `output.len() > CLIP.len() / 2`; adding fixed sleeps or retries; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-25 from [moq-dev/moq#14001](https://github.com/moq-dev/moq/issues/14001) (duplicate sighting [moq-dev/moq#14014](https://github.com/moq-dev/moq/issues/14014): 42,676 and 65,800 bytes exported at `grant.rs:197`).

### Code context

- `rs/moq-cli/src/integration/grant.rs:131-199`: following [moq-dev/moq#13575](https://github.com/moq-dev/moq/pull/13575), `echo_warns` treats the `feedback is outside` stderr warning (`warned(&mut stderr).await`, line `144`) as proof that the viewer has joined and notifies `joined` (line `145`). Because that warning logs independently of export media reads, a stalled `export` viewer can emit the warning before subscribing to the media tracks and join at group 2, failing `assert!(output.len() > CLIP.len() / 2)` at line `197`.

### Approach

1. **Reproduce deterministically**: inject a test-only delay between the feedback warning and media subscription (never by loading the host CPU) to prove the current handshake lets the publisher advance past group 1 before `export` reads media.
2. **Drive publishing from export output**: wait for the `export` viewer's stdout to emit its first bytes before sending `CLIP[HEAD..]`, and advance subsequent chunks only after exported output grows, keeping both the `output.len() > CLIP.len() / 2` assertion and the playback WAV size assertion.
3. **Verify under the injected delay**: confirm the test passes with the delay between warning and subscription and still fails if `export` stops reading media.

Public API: none. Wire: none.

## Closes

- [#14001](https://github.com/moq-dev/moq/issues/14001)
