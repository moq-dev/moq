# [M] Reversible admission pause and external-session drain on Admission and Trigger

## Goal

`kuic_sock::admission::Admission` and `moq_relay::shutdown::Trigger` support a
reversible pause/resume lifecycle (`Admission::pause(timeout: Option<Duration>)`
/ `Admission::resume()` and `Trigger::pause(timeout: Duration)` /
`Trigger::resume()`) alongside existing terminal `drain()` / `start()`
shutdown, backed by `Admission`'s single locked state so concurrent calls
across `Trigger` and `Observer::admission()` can never diverge while
admission-only `drain()` / `close()` stays distinct from `Trigger::start()` and
preserves any active pause cutoff. Calling `pause(timeout)` closes new public
admissions (on `--listen` and `--cluster-listen`), sends untimed GOAWAY to
accepted external sessions and ordinary dialed neighbor links, pauses neighbor
redials without terminating long-lived cluster background tasks (such as token
rotation), cuts pending public handshakes/auth/SETUP replies if the active
pause `timeout` expires, and enforces the `timeout` cutoff in the relay
strictly for the active pause generation while keeping `Relay::run`, bound
listeners, and any embedder-owned listener attached via
`Observer::exempt_from_pause()` alive. Calling `resume()` cancels the active
pause deadline, re-opens admissions, and dials fresh replacement neighbor links
(retiring already-GOAWAY'd links while keeping already-GOAWAY'd accepted
sessions draining without failing on a later pause or terminal shutdown).
Terminal `start()` supersedes an active pause (preserving closed admissions
when entered from `Paused`, while keeping today's late-arrival GOAWAY grace
when entered from `Active`, and still installing its shutdown window even if
admission was already closed independently). Proven on simulated time
(`kio::clock::sim`) and Linux `io_uring`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ make
`kuic_sock::admission::Admission` and `moq_relay::shutdown::Trigger` themselves
reversible with `pause` / `resume` (rejected: adding a separate `Relay`-only
standby handle beside `shutdown::Trigger`).

- **Single lock for admission gate and shutdown window (`REVIEW.md` -> State)**:
  - `kuic_sock::admission::Admission`'s existing `kio::Producer<AdmissionState>` lock
    is the **sole** source of truth for both the admission gate (open/paused/
    draining/closed, pause generation, pause deadline, active counts) and the
    relay shutdown window (`shutdown: Option<Window>`).
  - `shutdown::Trigger` and `shutdown::Observer` do not keep a second shadow
    watch channel: `Trigger::pause(timeout)`, `Trigger::resume()`, and
    `Trigger::start()` mutate `Admission` directly, and `Observer` reads
    terminal shutdown state, pause state, and pending admission counts directly
    from `Admission`. Calling `observer.admission().pause(...)` or
    `observer.admission().resume()` directly therefore drives the exact same
    pause state as `Trigger` with one lock and no nested locks.
  - Keep the shared `kio::Producer<AdmissionState>` **writable** even after
    `gate` reaches `Closed` (do not call `state.close()` on the producer when
    admission empties, because `kio::Producer::write()` turns read-only after
    closure at `rs/kio/src/producer.rs:115-119`). `enter()` refuses entry on
    `gate == Closed`, `poll_close()` waits for `gate` to reach `Closed`, and a
    subsequent `Trigger::start()` can always install `shutdown: Option<Window>`
    and wake `Observer::started()` even after admission-only `close()` has
    completed.
  - Keeping `gate` and `shutdown: Option<Window>` as separate fields under that
    same lock preserves today's contract that calling
    `observer.admission().drain()` or polling `close()` alone retires admission
    without waking `Observer::started()` or shutting down `Relay::run`.
- **`kuic_sock::admission::Admission` (`rs/kuic-sock/src/admission.rs`)**:
  - Model state inside `AdmissionState` under its single `kio::Producer` lock:
    - `PauseWindow { generation: u64, started: Instant, deadline: Option<Instant> }`
    - `gate`:
      - `Open`
      - `Paused(PauseWindow)`
      - `Draining { admitting: bool, pause: Option<PauseWindow> }`
      - `Closed { closed: Instant, pause: Option<PauseWindow> }`
    - `shutdown`: `Option<Window>` (`started: Instant, deadline: Instant`),
      installed only by the first terminal relay shutdown (`Trigger::start()`).
    - `next_generation: u64`: private counter read only inside `pause()` to
      mint the next `PauseWindow.generation`; readers read the active pause
      window strictly from `gate`.
    - `public_active: usize` and `exempt_active: usize` (tracking non-exempt
      and pause-exempt `Admitted` guards separately under the same lock).
  - Add `Admission::exempt_from_pause(&self) -> Admission`, returning a
    lightweight handle sharing the same `Arc<kio::Producer<AdmissionState>>`
    that marks its guards as exempt:
    - Normal (`exempt == false`) `enter()` admits in `Open` and
      `Draining { admitting: true, .. }`, returns `None` in `Paused(..)`,
      `Draining { admitting: false, .. }`, and `Closed { .. }`, and counts in
      `public_active`.
    - Exempt (`exempt == true`) `enter()` admits in `Open`, `Paused(..)`, and
      `Draining { admitting: true, .. }`, returns `None` in
      `Draining { admitting: false, .. }` and `Closed { .. }`, and counts in
      `exempt_active`.
  - `pause(&self, timeout: Option<Duration>) -> bool`: when `shutdown.is_none()`
    and `gate` is `Open`, mints `generation` from `next_generation` and
    transitions `gate` to
    `Paused(PauseWindow { generation, started: now, deadline })`, returning
    `true`. Idempotent while already `Paused(..)` (keeps the active
    `PauseWindow`, returning `true`); no-op returning `false` once `gate` is
    `Draining { .. }` / `Closed { .. }` or `shutdown.is_some()`.
  - `resume(&self) -> bool`: when `shutdown.is_none()`, transitions `gate`
    `Paused(..) -> Open`, re-opening `enter()` and returning `true` (no-op
    returning `true` in `Open`); rejected returning `false` once `gate` is
    `Draining { .. }` / `Closed { .. }` or `shutdown.is_some()`.
  - `drain(&self)` (keeping its existing additive signature) and
    `poll_close(&self, waiter)`:
    - Never touch `shutdown` and never call `state.close()` on the shared
      `kio::Producer`.
    - Transition `Open -> Draining { admitting: true, pause: None }` and
      `Paused(window) -> Draining { admitting: false, pause: Some(window) }`,
      retaining the active `PauseWindow` so admission-only drain during a timed
      pause keeps the pause generation, cutoff deadline, and redial hold in
      force rather than flipping `pause_state()` back to `Active` without an
      explicit `resume()`.
    - When `public_active + exempt_active == 0` (either immediately in
      `drain()` or when the last `Admitted` guard drops in `Draining`),
      transition `gate` to `Closed { closed: now, pause }` (preserving any
      retained `pause` so redials still stay held unless `resume()` was called)
      while keeping the `kio::Producer` writable.
    - `poll_close()` calls `self.drain()` and waits on the producer until
      `gate` is `Closed { closed, .. }`, resolving with `closed`.
  - Terminal relay shutdown (`Trigger::start()`): under the same writable
    producer lock, if `shutdown.is_none()`, installs
    `shutdown = Some(Window { started, deadline })` and applies the drain
    transition to `gate` if `gate` is still `Open`
    (`Draining { admitting: true, pause: None }`, preserving late-arrival
    GOAWAY grace) or `Paused(..)` (`Draining { admitting: false, pause: None }`,
    keeping paused refusal in force, or directly `Closed { closed: now, pause: None }`
    when active counts are 0). If `gate` is already `Draining` or `Closed` from
    an earlier admission-only `drain()`/`close()`, `gate` keeps its admitting/
    closed status (clearing any retained `pause`) while `shutdown` is still
    installed so `Observer::started()` wakes and drains on the installed
    deadline. Calling `Trigger::start()` again keeps the first `shutdown`
    window.
  - **Gap-free promotion of pre-pause admissions into `Serving` (tokio,
    WebSocket, and `io_uring`)**:
    - `moq-tokio` (`Request.active`) and WebSocket listeners already acquire an
      `Admitted` guard at transport acceptance and hold it through handshake,
      auth (`Connection::start`), and SETUP.
    - On `io_uring`, `Endpoint` stores `active: Option<Admitted>` in
      `driver::connection::State` (`rs/moq-uring/src/quic/driver/endpoint.rs:408`,
      dropped by `State::ended()` at `connection.rs:128` if the connection dies
      before accept completes). Add a one-time
      `moq_uring::quic::Connection::take_admission(&self) -> Option<Admitted>`
      called on the worker thread when `rs/moq-relay/src/uring.rs` constructs
      `uring::Request`, transferring ownership of that `Admitted` guard into
      `uring::Request` with zero gap (so if the QUIC connection closes before
      `uring::Request` is built, `State::ended()` drops it as before, and once
      transferred, `uring::Request` -> `Serving` holds it through auth, SETUP,
      and lease-end reporting just like `moq-tokio`).
    - Let `Observer::serve_admitted(admitted)` (while keeping `Observer::serve()`
      additive for callers without an `Admitted` guard) move the already-held
      `Admitted` guard from `Request` into `Serving` without dropping it or
      calling `Admission::enter()` a second time while `Paused`. `public_active`
      therefore counts every non-exempt connection continuously from transport
      acceptance through auth, SETUP, `Serving`, and lease end with zero gap.
- **Idempotent GOAWAY on `moq_net::Session` (`rs/moq-net/src/session.rs`)**:
  - Keep `Session::goaway(&self, goaway: Goaway) -> Result<(), Error>` unchanged
    (preserving its `Ok(())` on send or already-closed session and
    `Error::Duplicate` on a second send for existing callers).
  - Add an idempotent `Session::try_goaway(&self, goaway: Goaway) -> Result<bool, Error>`
    backed by `goaway::Producer`'s existing state (`rs/moq-net/src/goaway.rs:313`):
    return `Ok(true)` only when this call actually queues a GOAWAY, and
    `Ok(false)` whenever nothing is queued (either because a GOAWAY was already
    queued or because the session is already closed), so `moq-relay` never
    matches `Error::Duplicate` to recognize an expected repeat drain.
- **Separate terminal vs pause signals (`rs/moq-relay/src/shutdown.rs`,
  `connection.rs`, `cluster.rs`, `relay.rs`)**:
  - Keep `Observer::started()` and `Observer::deadline()` strictly
    **terminal-only** (observing `state.shutdown.is_some()` only, never waking
    on `Paused` or on admission-only `drain()`/`close()`), so cluster
    background tasks that treat them as process exit (token rotation at
    `cluster.rs:2365`, remote dial loops at `cluster.rs:2485,2509`, and link
    loops) never exit permanently on `Paused`.
  - Expose pause observation directly from `Admission` through
    `Observer::pause_state()` (reporting `Paused(window)` whenever
    `state.shutdown.is_none()` and `state.gate` carries an active `PauseWindow`,
    including across admission-only `Draining` and `Closed`, and `Active`
    otherwise):
    - Cluster dial loops observe the pause state to hold redials while paused
      and resume dialing only when `pause_state()` returns to `Active` on an
      explicit `resume()`; token rotation ignores it.
    - `Trigger::pause(timeout: Duration)` delegates to
      `self.admission.pause(Some(timeout))`. Non-exempt accepted sessions and
      ordinary dialed cluster links send an **untimed** GOAWAY
      (`Goaway::new()`, never arming `Session::goaway`'s un-cancellable
      per-session timeout timer) via `Session::try_goaway` and enforce
      `deadline` strictly while that pause `generation` stays active, without
      exiting `Relay::run` or closing listeners.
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
      pause-drain tallies, while still participating in terminal `shutdown` and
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
    - **Post-`resume()` GOAWAY behavior**: `Session::goaway` sends at most one
      GOAWAY per session on the wire, and `moq-lite-07` peers keep a GOAWAY'd
      session's routes demoted. Therefore:
      - Sessions and dialed links that already received a pause GOAWAY remain
        marked as draining after `resume()`, and are not force-closed at the
        cancelled pause deadline.
      - On `resume()`, dialed cluster loops open fresh replacement neighbor
        links and retire the GOAWAY'd links so peers immediately receive
        non-demoted routes.
      - On a later `pause()` or terminal `start()`, `Observer::drain()` calls
        `Session::try_goaway` (logging `Ok(false)` at `debug` rather than
        `warn`, with no separate `goaway_sent` flag and no error matching) and
        enforces the new deadline locally.
- **Public API**: additive methods on `kuic_sock::admission::Admission`
  (`pause(timeout: Option<Duration>)`, `resume()`, `exempt_from_pause()`),
  `moq_net::Session` (`try_goaway`), `moq_uring::quic::Connection`
  (`take_admission`), and `moq_relay::shutdown::Trigger`/`Observer`
  (`pause(timeout: Duration)`, `resume()`, non-exempt pause-drained wait,
  `pause_state()`, `exempt_from_pause()`, `serve_admitted`). No wire change.
- **Tests (`kio::clock::sim` + Linux `io_uring`)**:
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
     resolves it once the session leaves. Exercise this stalled-auth promotion
     on both `kio::clock::sim` and Linux `io_uring` workers. A companion case
     verifies a pre-pause public handshake/auth that remains stalled past
     `timeout` is cancelled at the pause deadline so pause-drain completion
     resolves cleanly.
  3. `pause(timeout)` followed by `resume()` re-opens admissions, keeps a
     still-connected GOAWAY'd session alive past the cancelled deadline, admits
     fresh external sessions, dials fresh replacement cluster links while
     retiring GOAWAY'd ones, keeps token rotation alive, and handles a second
     `pause()` or terminal `start()` on an already-GOAWAY'd session cleanly via
     `Session::try_goaway` (`Ok(false)`) while enforcing the new deadline (plus
     a unit test verifying `try_goaway` returns `Ok(false)` on an already-closed
     session while `goaway` keeps returning `Ok(())`).
  4. Concurrent `pause()` / `resume()` calls across cloned `Trigger` handles
     and `observer.admission()` never leave `Trigger`, `Observer`, and
     `Admission` out of sync.
  5. Calling `observer.admission().close().await` while idle leaves
     `Observer::started()` pending and `Relay::run` alive, and a subsequent
     `Trigger::start()` still writes `shutdown` to the writable producer and
     completes relay shutdown cleanly. A companion case calls `pause(timeout)`
     with an open public session ignoring GOAWAY and then awaits
     `observer.admission().close()`: the active pause window and deadline stay
     in force through admission-only drain, redials stay held, the session is
     force-closed at `timeout`, and `close()` resolves on time.
  6. Calling `resume()` after terminal `start()` returns `false`; terminal
     `start()` from `Active` keeps admitting late arrivals with GOAWAY until
     empty, while terminal `start()` from `Paused` keeps refusing new arrivals
     and drains exempt links too.
