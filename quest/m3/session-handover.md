# [L] A reconnecting connection hands its live session over on request, with no gap

## Goal

`@moq/net`'s `Connection` and `moq_tokio::Connection` gain `handover()`: the
connection dials a successor at once, signing fresh tokens through `Dials`,
while the live session keeps serving as a predecessor whose routes rank as
draining both locally and at the peer. Local readers move to the successor's
routes as they land, and the peer's readers move to the successor's
announcements, wherever the successor's route proves the same broadcast
identity (a different or unprovable identity keeps today's drain or restart,
never splicing another broadcast into a reader). The predecessor closes once it is idle and the successor's
announcements have synced, or at the handover cap. A subscription through
either end receives every frame across the handover. The same predecessor
rule applies to a peer's GOAWAY and to leaving the WebSocket fallback, which
today aborts open subscriptions with `GoawayTimeout`
([moq-dev/moq#10372](https://github.com/moq-dev/moq/issues/10372)).

Non-goals: wire changes; replacing in-band renewal where the session carries
it; `moq-ffi` (see Related).

## Plan

Decided 2026-12-05 (maintainer, `/quest-plan` from kixel.ai's certificate
renewal): ✅ an explicit, synchronous, fire-and-forget `handover()` in Rust
and JS (rejected: implicit triggers only, through a `tokens` change or a
`Dials` notification, which leaves `Dials` users and non-credential reasons
without a trigger and couples connection control to one credential
strategy; explicit only, which [the credential switch](/quest/m3/connection-credential-switch.md)
avoids by calling this same path). Gemini 4 Neon reviewed the shape
independently and agreed, moving the Rust method from `Connecting` (the
first-dial future) to `Connection`, beside `drain` and `hold`.
✅ One quest folding in `reconnect-fallback-handover.md` (the same mechanism,
self-initiated) and `goaway-migration-followups.md` (when a predecessor may
close), since all three meet at the predecessor (rejected: a separate quest
beside them). ✅ m3, as a named consumer waits on it (rejected: an exception
to m1's 2026-11-28 rule).

Why: kixel.ai's signed-in pages hold hour-long certificates, presented
through the URL's `auth` parameter (`urlAuth`, signed per dial through
`Dials`), and its devices hold 30-day ones. A relay re-checks a live session
against the credential it opened with, so each renewal must move every live
session before the old credential lapses. Composing two `Connection`s on one
shared origin from outside cannot do it: closing the old session before the
new one's announcements land leaves its readers no route, and their tracks
abort with the old session's close error (4 of 5 runs against a relay), while
waiting for those announcements makes it gapless (6 of 6). Nothing public
says when they have landed, and only the connection can rank the old
session's routes as draining.

API:

- `moq_net::Reconnect::handover(now)` asks for a successor; `moq_tokio::Connection::handover(&self)` and `Connection.handover(): void` in `@moq/net` drive it. Mirror the names.
- Synchronous and fire-and-forget: progress shows on `status` (JS stays `connected` while the predecessor serves; Rust's `Monitor` passes `Migrating`), `answered()`, and `failure`. A successor's failed dials report on `failure` while the predecessor serves, and only a give-up sets `error`.
- Calls coalesce: one successor at a time, and a call during any dial (the first, a reconnect, or a successor) hands over once that dial establishes, so a renewal is never lost. With no dial in flight and no session, as while backing off, the next dial takes the latest tokens anyway, so it does nothing. It throws on a handle that shares its loop with others, whose subscriptions it would end; a handle is private with `share: false` or any option that implies a private loop (`requiresPrivate` in `js/net/src/connection/pool.ts`, which `tokens` and `urlAuth` trigger).
- A handover we start, unlike a peer's GOAWAY, has no peer deadline: the predecessor serves until a successor establishes, and the handover cap counts from then. A successor that fails retries on the backoff, reporting on `failure`, while the predecessor serves, until the predecessor itself ends.
- Pace repeated handovers of a session younger than `backoff.healthy` through the backoff, so a caller cannot spin-dial.

Implementation guidance (from the review of the shape; check each against the code):

- Reuse the self-initiated path that leaving the fallback takes: `Reconnect::probed` in `rs/moq-net/src/reconnect.rs` and the `Reached` branch of `Reload` in `js/net/src/connection/reload.ts`.
- Sending our own GOAWAY does not rank local routes as draining today. In Rust, `goaway::Handle::send` (`rs/moq-net/src/goaway.rs`) sets the trigger but not `going_away`, which also guards against a duplicate peer GOAWAY. In JS, `leave()` (`js/net/src/lite/connection.ts`, `js/net/src/ietf/connection.ts`) frees the auth handle, but the subscriber watches only the peer's GOAWAY. Demote local routes on leaving without tripping the duplicate check. This is the fix for #10372.
- Drain the live session before the successor's dial presents, or the `auth::Handle` refuses a second active session (`js/net/src/auth_session.ts`).
- Close an idle predecessor once the successor's announcements have synced, in both languages, keeping the handover cap as the upper bound. That needs a per-session "announcements synced" readiness, which moq-net does not expose yet: lite-07's announce sync, the IETF equivalent, or a bound where the version cannot say (lite-05/06), so those handovers have a close rule short of the cap. JS also needs an idle signal mirroring `Session::poll_idle`, and should close early instead of holding the predecessor for `goaway.handover`. This applies to a peer's GOAWAY too, so an unsubscribed broadcast never reads as ended and started again across a migration. First check whether [moq-dev/moq#8375](https://github.com/moq-dev/moq/pull/8375)'s offline-not-END already hides that flap from listeners.
- Keep following a redirect the draining predecessor's peer sends (`#follow` in `reload.ts`, the fallback redirect in `reconnect.rs`).
- Extend the reconnect `klaw` checks in `rs/moq-tokio/src/connection/handover.rs` and run them with `just rs test -p moq-tokio --lib -E "test(connection::handover::)"`.

Tests, on simulated time over the mock transport where possible:

- A subscription through the connection that hands over reads every frame of a live track across it, in each language. So does a subscription through the peer to a broadcast the connection publishes.
- The same for leaving the WebSocket fallback (the #10372 reproduction: QUIC answering only after WebSocket won).
- A broadcast announced on both sessions and subscribed by nobody shows no end across a migration, and a busy predecessor waits for its readers until the cap.
- Coalescing, the no-op states, the shared-connection refusal, and pacing.

Public API: additive `handover()` on `moq_net::Reconnect`, `moq_tokio::Connection`, and `@moq/net`'s `Connection`, plus the announce-sync and idle readiness it needs. Wire: none.

## Closes

- [#10372](https://github.com/moq-dev/moq/issues/10372)

## Related

- [Credential switch](/quest/m3/connection-credential-switch.md) - a `tokens` change the session cannot carry hands over through this
- [FFI handover](/quest/m4/ffi-handover.md) - `MoqSession::handover()` for the bindings
