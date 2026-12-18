# [M] Relay activity names the stream serving each active subscription

## Goal

`moq-relay`'s passive activity snapshot (`activity::Handle::snapshot`) tells,
for each established session, which stream serves each active subscription:
its path with the serving route's incarnation, one entry per distinct pair.
Two identities serving one path at once both show. That happens when an
existing subscription stays on the previous winner while a newer request
resolves to its replacement. A subscription whose serving stream is not known
yet shows as unknown, never as the path's current winner. The identity is
captured when the serving selection becomes known, without subscribing to
media or opening a reader.

## Plan

Imported 2026-12-17 from [#12175](https://github.com/moq-dev/moq/issues/12175).

Today `Connection::subscriptions` in `rs/moq-relay/src/session/activity.rs`
is a deduplicated `Vec<Path>` from `moq_net::Session::subscriptions`.
`stats::Observation` in `rs/moq-net/src/stats.rs` counts it per `Path` as
readers open and close (`Reader::open`/`close`). Joining those paths to
`Handle::routes(path)` attributes a replacement to the original subscription.
[The in-flight broadcast test](https://github.com/moq-dev/moq/blob/4d8b4322b9/rs/moq-net/src/model/origin/tests.rs#L7592-L7633)
shows the original subscription keeping the old stream while a fresh request
resolves to another identity.

- **Count by stream**: in `moq-net`, under the `_relay` feature, key
  `Observation`'s counts by path plus an optional `origin::Incarnation`. A
  reader opens under "unknown" and moves to the incarnation when its
  subscription binds to the route that serves it, so a later winner never
  relabels it. Notify `Changes` on every move, as opens and closes do.
- **Expose it**: add `activity::Stream { path: Path, incarnation:
  Option<origin::Incarnation> }` (`#[non_exhaustive]`), and replace
  `Connection::subscriptions: Vec<Path>` with `Connection::streams:
  Vec<Stream>`, one entry per distinct pair, filled by a `Session` accessor
  that replaces `subscriptions()`. The activity API has never shipped
  (`origin/release` has no `rs/moq-relay/src/session/activity.rs` on
  2026-12-17), so it changes in place with no deprecation. If a cut publishes
  it before this lands, add `streams` beside a deprecated `subscriptions`
  instead.
- **Test** a passive snapshot following the issue's replacement sequence: an
  existing subscription on the first identity, a second publisher winning the
  path, and a fresh subscription. The snapshot shows both incarnations on the
  one path, the old subscription still on the first, and nothing subscribes
  to media. Add a case with two identities on one path concurrently and one
  with an unresolved subscription reading unknown.

Decided 2026-12-17 (afk, /quest-afk): a structured view keyed by path and
incarnation on each connection, replacing the unpublished path list in place
(rejected: per-track attribution, listing each subscribed track with its
incarnation, which costs a map entry per track for a question asked per
stream; keeping a deprecated `subscriptions` for an API no release carries).

`moq-relay` activity has no JS or `moq-ffi` counterpart, so this is Rust only.

Public API: `activity::Stream` and `Connection::streams` replace the
unpublished `Connection::subscriptions` (no released consumer). Wire: none.

## Closes

- [#12175](https://github.com/moq-dev/moq/issues/12175)
