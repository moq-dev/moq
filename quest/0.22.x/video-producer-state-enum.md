# [S] Unify moq-video Producer encoding/target state and remove re-entrant unwritten flag

## Goal

Collapse the duplicated disabled state across `Encoding` and `rate::Target` (plus `Disabled`-only fields `ceiling_only` and `resume_retry`) inside `moq-video`'s `encode::Producer` (`rs/moq-video/src/encode/producer.rs`) into one lifecycle enum, and remove the cancel-unsafe re-entrant `unwritten: bool` flag by passing the open-encoder intent explicitly to `follow()`.

Non-goals: any public API or wire change (`just api-diff --deny` passes); changing ABR rate-control or simulcast rung selection behavior.

## Plan

In `rs/moq-video/src/encode/producer.rs:110-163`, `Producer` currently splits one lifecycle across four separate fields:

- `encoding: Encoding` (`Open(Sink) | Idle | Disabled`) at `producer.rs:110,129`
- `target: rate::Target` (`Enabled(Rate) | Disabled`) at `producer.rs:147` — duplicates the `Disabled` state alongside `Encoding::Disabled`
- `ceiling_only: bool` (`producer.rs:155`) and `resume_retry: Option<kio::clock::Instant>` (`producer.rs:157`) — meaningful only while disabled under congestion
- `unwritten: bool` (`producer.rs:160`) — mutated around an `.await` in `unwatched()` (`producer.rs:451-455`: `self.unwritten = true; self.follow().await; self.unwritten = false;`), acting as implicit dynamic-scoped state that stays stuck `true` if the future is cancelled mid-await.

Collapse these invariants structurally:

1. **Merge `encoding`, `target`, `ceiling_only`, and `resume_retry` into one `Encoding` enum** (`rs/moq-video/src/encode/producer.rs:105-163` and its callers in `producer.rs`):
   - Make `Encoding` own the active bitrate or disabled resume policy directly:
     - `Encoding::Open { sink: Sink, target: Rate }`
     - `Encoding::Idle { target: Rate }`
     - `Encoding::Disabled { ceiling_only: bool, retry_at: Option<kio::clock::Instant> }`
   - Remove the separate `target`, `ceiling_only`, and `resume_retry` fields from `Producer`. Leaving `Disabled` drops `ceiling_only` and `retry_at` automatically (or resets them explicitly only when re-entering `Disabled`), and `Open`/`Idle` can never disagree with `target` about whether the rung is disabled.
2. **Eliminate `self.unwritten: bool`** (`rs/moq-video/src/encode/producer.rs:160,451-455` and `follow()`):
   - Remove `unwritten: bool` from `Producer`.
   - Pass a clear parameter (e.g. `open_on_resume: bool` or `enum FollowMode { Live, Unwatched }`) directly into `follow(...)` so `unwatched()` calls `self.follow(FollowMode::Unwatched).await` with zero mutable re-entrancy flag across `.await`.

Verify:

- All `moq-video` encoder, simulcast rung, congestion-disable/resume, and unwatched-idle unit and integration tests pass.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [Hold moq-mux Producer group state in one phase enum](/quest/0.22.x/mux-producer-phase-enum.md) - sibling `REVIEW.md -> State` producer cleanup in `moq-mux`
