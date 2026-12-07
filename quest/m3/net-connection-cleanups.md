# [S] Clean up moq-net session and reconnect internal state

## Goal

After [session handover](/quest/m3/session-handover.md) lands, `moq-net` collapses `session.rs` `Closing` under one lock, removes the redundant `Session.auth` field, and deduplicates `goaway.rs`'s `state.poll` helpers without changing any public API.

Non-goals: changing public APIs or reconnect runtime behavior (replacing `reconnect::Config.once` and changing `Reconnect::new`'s public signature live in [reconnect-mode-enum](/quest/0.23.0/reconnect-mode-enum.md)).

## Plan

Split from [moq-dev/moq#10895](https://github.com/moq-dev/moq/issues/10895) (internal-only half; stays beside [session handover](/quest/m3/session-handover.md), which it requires).

All three internal items verified on `main`:
1. `rs/moq-net/src/session.rs:61-99`: `Closing` splits one close state across `local: AtomicBool` and `sent: Mutex<Option<..>>` (against `REVIEW.md` single-lock rule). Collapse to one `Mutex<Option<Sent { code, cause, local }>>` with a `close_local` helper.
2. `rs/moq-net/src/session.rs:268-272, 729-730`: `Session.auth` always equals `link.handle()`, and `poll_accepted`/`is_silent` only forward to `link`; drop the redundant field.
3. `rs/moq-net/src/goaway.rs:112-119, 155-164, 283-290, 310-316`: generalize `#10777`'s `poll_present` into one `poll_set` helper for all four `state.poll(..)` copies.

Note: `Reconnect::new(config, targets, now)` is public in `moq-net` `0.22.0` (`rs/moq-net/src/lib.rs:179`, `rs/moq-net/src/reconnect.rs:553`), and seeding an empty `Tokens` inside `new` would overwrite credentials supplied via `Client::with_auth` (`reconnect.rs:341, 974`). Taking `auth::Tokens` in `Reconnect::new` is therefore deferred whole to [reconnect-mode-enum](/quest/0.23.0/reconnect-mode-enum.md) so this quest stays strictly internal and patch-safe.

Public API: none. Wire: none.

## Required

- [Hand a reconnecting connection's live session over on request](/quest/m3/session-handover.md) - rewrites `reconnect.rs` and `goaway.rs` ([moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777))

## Related

- [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23.0/reconnect-mode-enum.md) - breaking public API follow-up from the same audit
- [#10895](https://github.com/moq-dev/moq/issues/10895)
