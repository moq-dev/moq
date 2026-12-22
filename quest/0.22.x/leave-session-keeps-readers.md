# [M] A connection that leaves a session keeps its readers

## Goal

When a connection moves off a live session, no open subscription through either
end fails, wherever the successor's route proves the same broadcast identity (a
different or unprovable identity keeps today's drain or restart, never splicing
another broadcast into a reader). The old session keeps serving as a predecessor
whose routes rank as draining locally and at the peer, and closes once it is idle
and the successor's announcements have synced, or at the handover cap. One rule
covers a peer's GOAWAY and leaving the WebSocket fallback, which today aborts open
subscriptions with `GoawayTimeout`
([moq-dev/moq#10372](https://github.com/moq-dev/moq/issues/10372)). Rust and JS
match.

Non-goals: a public `handover()` method; wire changes; replacing in-band renewal
where the session carries it.

## Plan

Decided 2026-12-21 (maintainer): ✅ build only the internal fix (rejected: also
shipping a public `handover()` in Rust, JS, and the bindings). Its one consumer was
kixel.ai's hourly certificate renewal, which now renews in band on the live
session. This supersedes the 2026-12-05 decision for a public method and closed
[moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777).

Decided 2026-12-05 (maintainer): ✅ one quest folding in
`reconnect-fallback-handover.md` (the same mechanism, self-initiated) and
`goaway-migration-followups.md` (when a predecessor may close), since both meet at
the predecessor (rejected: separate quests).

[moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777) is the reference: it
fixes #10372 on the 2026-12-07 tree with models and tests. Take its predecessor
rule and local demotion without `handover()`, and without its breaking change to
`moq_net::Reconnect::predecessor()`, which `phase = "additive"` refuses. Keep one
internal entry point that starts a handover, since
[the credential switch](/quest/m3/connection-credential-switch.md) calls it.

That entry point keeps the rules settled for the public method on 2026-12-05:

- Calls coalesce into one successor at a time. A call during any dial (the first, a reconnect, or a successor) hands over once that dial establishes, so a renewal is never lost. With no session and no dial, as while backing off, it does nothing, since the next dial takes the latest tokens.
- The predecessor serves until a successor establishes, and the handover cap counts from then. A successor that fails retries on the backoff, reporting on `failure`, while the predecessor serves.
- The live session drains before the successor presents its tokens, or the `auth::Handle` refuses a second active session (`js/net/src/auth_session.ts`).
- Handovers of a session younger than `backoff.healthy` are paced through the backoff.

Implementation guidance (check each against the code):

- Start from the self-initiated path that leaving the fallback takes: `Reconnect::probed` in `rs/moq-net/src/reconnect.rs` and the `Reached` branch of `Reload` in `js/net/src/connection/reload.ts`.
- Sending our own GOAWAY does not rank local routes as draining today. In Rust, `goaway::Handle::send` (`rs/moq-net/src/goaway.rs`) sets the trigger but not `going_away`, which also guards against a duplicate peer GOAWAY. In JS, `leave()` (`js/net/src/lite/connection.ts`, `js/net/src/ietf/connection.ts`) frees the auth handle, but the subscriber watches only the peer's GOAWAY. Demote only that session's routes, without tripping the duplicate check and without telling the peer the whole node is draining. This is the fix for #10372.
- Close an idle predecessor once the successor's announcements have synced, in both languages, keeping the handover cap as the upper bound. That needs a per-session "announcements synced" readiness: lite-07's announce sync, the IETF equivalent, or a bound where the version cannot say (lite-05/06). JS also needs an idle signal mirroring `Session::poll_idle`. A successor that closes before it syncs must not let the predecessor go. First check whether [moq-dev/moq#8375](https://github.com/moq-dev/moq/pull/8375)'s offline-not-END already hides that flap from listeners.
- Keep following a redirect the draining predecessor's peer sends (`#follow` in `reload.ts`, the fallback redirect in `reconnect.rs`).
- Extend the reconnect `klaw` checks in `rs/moq-tokio/src/connection/handover.rs` and run them with `just rs test -p moq-tokio --lib -E "test(connection::handover::)"`.

Tests, on simulated time over the mock transport where possible:

- The #10372 reproduction, in each language: QUIC answers only after WebSocket won, and a live subscription through the connection reads every frame across the switch. So does a peer's subscription to a broadcast the connection publishes.
- A broadcast announced on both sessions and subscribed by nobody shows no end across a migration, and a busy predecessor waits for its readers until the cap.
- The entry point: coalescing, a call during a dial, a failed successor, and pacing.
- Leaving one session demotes only that session's routes, and the peer sees no node-wide drain.

Public API: none. Wire: none.

## Closes

- [#10372](https://github.com/moq-dev/moq/issues/10372)

## Related

- [Credential switch](/quest/m3/connection-credential-switch.md) - a `tokens` change the session cannot carry hands over through this
