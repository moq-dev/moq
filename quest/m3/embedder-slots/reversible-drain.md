# [M] Reversible admission pause and external-session drain on Admission and Trigger

## Goal

`moq_net::server::Admission` and `moq_relay::shutdown::Trigger` support a
reversible pause/resume lifecycle (`Admission::pause(timeout: Option<Duration>)`
/ `Admission::resume()` and `Trigger::pause(timeout: Duration)` /
`Trigger::resume()`) alongside existing terminal `drain()` / `start()`
shutdown, backed by `Admission`'s single locked lifecycle state so concurrent
calls across `Trigger` and `Observer::admission()` can never diverge. Calling
`pause(timeout)` closes new public admissions (on `--listen` and
`--cluster-listen`), sends untimed GOAWAY to accepted external sessions and
ordinary dialed neighbor links, pauses neighbor redials without terminating
long-lived cluster background tasks (such as token rotation), cuts pending
public handshakes/auth/SETUP replies if the active pause `timeout` expires, and
enforces the `timeout` cutoff in the relay strictly for the active pause
generation while keeping `Relay::run`, bound listeners, and any embedder-owned
listener attached via `Observer::exempt_from_pause()` alive. Calling `resume()`
cancels the active pause deadline, re-opens admissions, and dials fresh
replacement neighbor links (retiring already-GOAWAY'd links while keeping
already-GOAWAY'd accepted sessions draining without failing on a later pause or
terminal shutdown). Terminal `start()` supersedes an active pause (preserving
closed admissions when entered from `Paused`, while keeping today's
late-arrival GOAWAY grace when entered from `Active`). Proven on simulated time
(`kio::clock::sim`).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ make
`moq_net::server::Admission` and `moq_relay::shutdown::Trigger` themselves
reversible with `pause` / `resume` (rejected: adding a separate `Relay`-only
standby handle beside `shutdown::Trigger`).

- **Single source of truth for pause and admission state (`REVIEW.md` -> State)**:
  - `moq_net::server::Admission`'s existing `kio::Producer<AdmissionState>` lock
    is the **sole** source of truth for lifecycle state, pause generation,
    active pause/terminal deadlines, and active connection counts.
  - `shutdown::Trigger` and `shutdown::Observer` do not keep a second shadow
    watch channel for pause state: `Trigger::pause(timeout)`,
    `Trigger::resume()`, and `Trigger::start()` mutate `Admission` directly,
    and `Observer` reads terminal shutdown state, pause state, and pending
    admission counts directly from `Admission`. Calling
    `observer.admission().pause(...)` or `observer.admission().resume()`
    directly therefore drives the exact same lifecycle state as `Trigger` with
    one lock and no nested locks.
- **`moq_net::server::Admission` (`rs/moq-net/src/server.rs`)**:
  - Model admission state inside `AdmissionState` under its single
    `kio::Producer` lock with:
    - `lifecycle`: `Active | Paused { generation: u64, started: Instant, deadline: Option<Instant> } | Draining { admitting: bool, started: Instant, deadline: Option<Instant> } | Closed { started: Instant, deadline: Option<Instant>, closed: Instant }`
    - `generation: u64` (monotonically incremented on each `Active -> Paused`
      transition)
    - `public_active: usize` and `exempt_active: usize` (tracking non-exempt
      and pause-exempt `Admitted` guards separately under the same lock).
  - Add `Admission::exempt_from_pause(&self) -> Admission`, returning a
    lightweight handle sharing the same `Arc<kio::Producer<AdmissionState>>`
    that marks its guards as exempt:
    - Normal (`exempt == false`) `enter()` admits in `Active` and
      `Draining { admitting: true, .. }`, returns `None` in `Paused`,
      `Draining { admitting: false, .. }`, and `Closed`, and counts in
      `public_active`.
    - Exempt (`exempt == true`) `enter()` admits in `Active`, `Paused`, and
      `Draining { admitting: true, .. }`, returns `None` in
      `Draining { admitting: false, .. }` and `Closed`, and counts in
      `exempt_active`.
  - `pause(&self, timeout: Option<Duration>) -> bool`: transitions
    `Active -> Paused { generation: next, started: now, deadline }` without
    closing the `kio::Producer` when active counts reach 0. Idempotent while
    already `Paused` (keeps the active pause generation and deadline); no-op
    returning `false` once terminal `Draining`/`Closed` has begun.
  - `resume(&self) -> bool`: transitions `Paused -> Active`, re-opening
    `enter()` and returning `true` (no-op returning `true` in `Active`;
    rejected returning `false` once terminal `Draining`/`Closed` has begun).
  - `drain(&self)` (keeping its existing additive signature) and terminal
    deadline drain (`Trigger::start()`): close the `kio::Producer` permanently
    once `public_active + exempt_active == 0`. From `Active`, enter
    `Draining { admitting: true, .. }` so late arrivals (cached DNS resolves,
    pool aliases) keep receiving the documented GOAWAY and remaining grace
    period until the relay empties; from `Paused`, enter
    `Draining { admitting: false, .. }` so the paused admission cutoff stays in
    force.
  - **Gap-free promotion of pre-pause admissions into `Serving`**: every
    transport listener (`moq-tokio`, `moq-uring`, WebSocket) already acquires
    an `Admitted` guard at transport acceptance and holds it on `Request`
    through handshake, auth (`Connection::start`), and SETUP. Let
    `Observer::serve_admitted(admitted)` (while keeping `Observer::serve()`
    additive for callers without an `Admitted` guard) transfer that
    already-held `Admitted` guard into `Serving` without dropping it or calling
    `Admission::enter()` a second time while `Paused`. `public_active`
    therefore counts every non-exempt connection continuously from transport
    acceptance through auth, SETUP, and `Serving` with zero gap.
- **Separate terminal vs pause signals (`rs/moq-relay/src/shutdown.rs`,
  `connection.rs`, `cluster.rs`, `relay.rs`)**:
  - Keep `Observer::started()` and `Observer::deadline()` strictly
    **terminal-only** (resolving only on `Draining` / `Closed`), so cluster
    background tasks that treat them as process exit (token rotation at
    `cluster.rs:2365`, remote dial loops at `cluster.rs:2485,2509`, and link
    loops) never exit permanently on `Paused`.
  - Expose pause observation directly from `Admission` through
    `Observer::pause_state()` (reporting
    `Active | Paused { generation, started, deadline }`):
    - Cluster dial loops observe the pause state to hold redials while `Paused`
      and resume dialing on `resume()`; token rotation ignores it.
    - `Trigger::pause(timeout: Duration)` delegates to
      `self.admission.pause(Some(timeout))`. Non-exempt accepted sessions and
      ordinary dialed cluster links send an **untimed** GOAWAY
      (`Goaway::new()`, never arming `Session::goaway`'s un-cancellable
      per-session timeout timer) and enforce `deadline` strictly while that
      pause `generation` stays active, without exiting `Relay::run` or closing
      listeners.
    - Pending public handshakes, auth decisions (`Observer::admit`), and SETUP
      replies in `Connection::start` also race against the active pause
      generation's deadline (just as they race against terminal `expired()`),
      cancelling and dropping their `Admitted` guard if the active pause
      deadline expires before they finish, and letting them complete normally
      if `resume()` cancels the pause first.
    - **Exempt internal peer listeners (embedder-owned)**: `Relay`'s built-in
      `--listen` and `--cluster-listen` both share the main pauseable
      `shutdown.admission` so ordinary inbound neighbor links pause and receive
      GOAWAY. Add `Observer::exempt_from_pause(&self) -> Observer` (carrying
      `self.admission.exempt_from_pause()` and ignoring pause signals and
      pause-drain tallies, while still participating in terminal `Stopping` and
      `drained()`). An embedder running its own internal peer listener
      (`moq_tokio::Server` + `moq_relay::Connection`, using the existing
      `relay.cluster()` / `relay.auth()` / `relay.sessions()` pattern) passes
      that exempt observer and its `admission()` so cross-slot peer links stay
      open and can connect or redial during `Paused`. Standalone `moq-relay`'s
      cross-generation handoff link stays scoped to
      [quest/m4/relay-handoff-routes.md](/quest/m4/relay-handoff-routes.md).
    - **Non-exempt pause drain completion**: expose a pause-drained wait on
      `Observer` that resolves for an active pause once **both**
      `admission.public_active == 0` (every pre-pause public transport
      handshake, pending auth, pending SETUP reply, and non-exempt `Serving`
      session has left) **and** the non-exempt session/link tally is zero
      (`open == 0` and `ending == 0`, so sessions still reporting lease end and
      ordinary dialed cluster links are waited on too). Exempt connections
      count only in `exempt_active` and an exempt tally, so they never block
      pause drain completion.
    - **Post-`resume()` GOAWAY behavior**: `Session::goaway` already enforces
      at-most-once GOAWAY on the wire and returns `moq_net::Error::Duplicate`
      on a second call, and `moq-lite-07` peers keep a GOAWAY'd session's
      routes demoted. Therefore:
      - Sessions and dialed links that already received a pause GOAWAY remain
        marked as draining after `resume()`, and are not force-closed at the
        cancelled pause deadline.
      - On `resume()`, dialed cluster loops open fresh replacement neighbor
        links and retire the GOAWAY'd links so peers immediately receive
        non-demoted routes.
      - Do not add a separate per-session `goaway_sent` flag in the relay; on a
        later `pause()` or terminal `start()`, call `Session::goaway` and treat
        `Err(moq_net::Error::Duplicate)` as expected (logging at `debug` rather
        than `warn`) while still enforcing the new deadline locally.
    - `Trigger::start()` (existing terminal shutdown) transitions
      `Active | Paused -> Draining` on `Admission` and supersedes any active
      pause.
- **Public API**: additive methods on `moq_net::server::Admission`
  (`pause(timeout: Option<Duration>)`, `resume()`, `exempt_from_pause()`) and
  `moq_relay::shutdown::Trigger`/`Observer` (`pause(timeout: Duration)`,
  `resume()`, non-exempt pause-drained wait, `pause_state()`,
  `exempt_from_pause()`, `serve_admitted`). No wire change.
- **Tests (`kio::clock::sim`)**:
  1. `pause(timeout)` refuses new public sessions (on `--listen` and
     `--cluster-listen`), admits a new or redialing link on an embedder-owned
     `moq_tokio::Server` wired with `shutdown.exempt_from_pause()`, sends
     untimed GOAWAY to external sessions, force-closes an external session
     ignoring GOAWAY at `timeout`, and resolves non-exempt pause-drain
     completion while keeping `Relay::run`, listeners, token rotation, and the
     exempt internal peer link open.
  2. A public transport admitted right before `pause(timeout)` stalls awaiting
     authentication: polling pause-drain completion asserts it stays **pending**
     before releasing the auth decision; once auth succeeds after `pause()`,
     the connection promotes its `Admitted` guard cleanly into `Serving`
     without a gap, keeps pause-drain completion pending while serving, and
     resolves it once the session leaves. A companion case verifies a pre-pause
     public handshake/auth that remains stalled past `timeout` is cancelled at
     the pause deadline so pause-drain completion resolves cleanly.
  3. `pause(timeout)` followed by `resume()` re-opens admissions, keeps a
     still-connected GOAWAY'd session alive past the cancelled deadline, admits
     fresh external sessions, dials fresh replacement cluster links while
     retiring GOAWAY'd ones, keeps token rotation alive, and handles a second
     `pause()` or terminal `start()` on an already-GOAWAY'd session cleanly
     (treating `Error::Duplicate` as expected and enforcing the new deadline).
  4. Concurrent `pause()` / `resume()` calls across cloned `Trigger` handles
     and `observer.admission()` never leave `Trigger`, `Observer`, and
     `Admission` out of sync.
  5. Calling `resume()` after terminal `start()` returns `false`; terminal
     `start()` from `Active` keeps admitting late arrivals with GOAWAY until
     empty, while terminal `start()` from `Paused` keeps refusing new arrivals
     and drains exempt links too.
