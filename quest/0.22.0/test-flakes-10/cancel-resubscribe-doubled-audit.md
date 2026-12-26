# [S] Exempt zero-overlap cancel-then-resubscribe from route_audit doubled check

## Goal

Refine `route_audit`'s `Mesh::doubled()` invariant (`rs/moq-net/tests/integration/route_audit/mod.rs:203-216`) so zero-overlap cancel-then-resubscribe transfers do not fail the duplicate-link-traffic check, while continuous-demand and live-overlapping duplicate transfers remain strictly forbidden. `route_audit::failures::failures_at_one_instant::seeded` passes on `MOQ_ROUTE_SEED=35`, `MOQ_ROUTE_SEED=2369`, and a 50-seed sweep (`MOQ_ROUTE_CASES=50`).

Non-goals: weakening `Mesh::doubled()` globally or ignoring duplicates after any stream reset; extending `moq-lite-07`'s `Continues` handover to already-ended subscriptions; lingering upstream subscriptions after downstream demand drops to zero; any public API or wire changes.

## Plan

Imported 2026-12-25 from [#14239](https://github.com/moq-dev/moq/issues/14239).

Decided 2026-12-25 (maintainer, following adversarial review): ✅ refine `Mesh::doubled()` in `route_audit` to distinguish continuous-demand / live-overlap duplication (which stays strictly forbidden and is fixed by [moq-dev/moq#14181](https://github.com/moq-dev/moq/pull/14181)'s live-only `Continues` wire handover) from zero-overlap cancel-then-resubscribe, where the per-session upstream copy's demand genuinely dropped to zero (`TrackServeRun::poll_unwanted` at `rs/moq-net/src/lite/subscriber/serve.rs:397-417` or idle teardown in `TrackServe::begin_subscription` at `rs/moq-net/src/lite/subscriber/subscribe.rs:998-1025` cancelled the old subscription and discarded in-flight groups, as in seed 35 where downstream relays briefly ask `R0` for the other ingest's route and drop it even while `R0`'s own local `Reader` reads from another route) and a later independent demand opened a new `SUBSCRIBE`.

Rejected options:
- **Extending `#14181`'s `Continues` to recently ended subscriptions**: creates a silent hole/stall hazard if cancelled unidirectional group streams are dropped or reset in flight, and requires bounded post-cancel DoS history on both peers across Rust, JS, and the wire format.
- **Briefly lingering upstream subscriptions after the last reader leaves**: contradicts `IDLE_LINGER` (`rs/moq-net/src/model/track.rs:120-129`, "A lingering track holds no upstream subscription") and the idle-cancel rule (`rs/moq-net/src/lite/subscriber/subscribe.rs:998-1025`), and still races whenever `RTT > linger`.

### 1. Track subscription lifecycle in `route_audit`

- Guardrail: do **not** blindly ignore duplicates after any reset or weaken `Mesh::doubled()` globally.
- Use `MockSession`'s recorded bidi and uni stream data (`rs/moq-net/tests/integration/support/mock.rs:1342-1367`, `uni_writes`, `record_bidi_writes`, `bidi_writes`) and `lite-07` Group Stream `subscribe_id` headers (`rs/moq-net/tests/integration/support/lite07.rs:69-79`, `GROUP_STREAM` / `group_header`; `drafts/draft-lcurley-moq-lite.md:1057`), recording any minimal per-stream cancel/open ordering needed in `MockSession` or `route_audit`, so a duplicate group on `(from, to)` is exempted **only** when the earlier subscription's `SUBSCRIBE` stream was actually cancelled by the subscriber **before** the second `SUBSCRIBE` was sent (strictly zero live overlap).
- Any live-overlapping duplicate (such as `#14181`'s `a_route_moving_behind_one_distant_next_hop_resends_no_group`) must still fail `Mesh::doubled()`. (Whether the per-session copy's demand actually reached zero before cancel is enforced by `reject_unwanted` / `abort_unwanted` in `serve.rs:403` and `serve.rs:581`, not inferred from the wire by `Mesh::doubled()`.)

### 2. Verify

- Replay `MOQ_ROUTE_SEED=35 MOQ_ROUTE_CASES=1` and `MOQ_ROUTE_SEED=2369 MOQ_ROUTE_CASES=1`, plus a 50-seed sweep (`MOQ_ROUTE_CASES=50`), on `route_audit::failures::failures_at_one_instant::seeded` (`rs/moq-net/tests/integration/route_audit/failures.rs:186-203`).
- Add a negative-control test verifying that live-overlapping duplicates across two subscriptions on `(from, to)` still fail `Mesh::doubled()`.
- Run `just check`.

Public API: none. Wire: none.

## Required

- [Prevent a group from crossing a relay link twice on simultaneous relay deaths](/quest/0/group-crosses-link-twice.md) - lands the live-only `Continues` wire handover ([moq-dev/moq#14181](https://github.com/moq-dev/moq/pull/14181)) that eliminates live-overlap duplication

## Closes

- [#14239](https://github.com/moq-dev/moq/issues/14239)

## Related

- [Resume past salvaged frames when a relay re-subscribes after upstream death](/quest/0.22.0/resume-past-failed-copy-frames.md) - sibling duplicate-link-traffic fix for mid-group upstream death under multi-frame groups
