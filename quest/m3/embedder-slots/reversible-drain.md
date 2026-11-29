# [M] Reversible admission pause and external-session drain on Admission and Trigger

## Goal

`moq_net::server::Admission` and `moq_relay::shutdown::Trigger` support a
reversible `pause(timeout)` / `resume()` lifecycle alongside existing terminal
`drain()` / `start()` shutdown, coordinated under one lock so concurrent
`pause`/`resume` calls cannot interleave. Calling `pause(timeout)` closes new
public admissions, sends untimed GOAWAY to accepted external sessions and
ordinary dialed neighbor links, pauses neighbor redials without terminating
long-lived cluster background tasks (such as token rotation), and enforces the
`timeout` cutoff in the relay strictly for the active pause generation while
keeping `Relay::run`, bound listeners, and a dedicated exempt internal peer
listener alive. Calling `resume()` cancels the active pause deadline, re-opens
admissions, and dials fresh replacement neighbor links (retiring already
GOAWAY'd links while keeping already-GOAWAY'd accepted sessions draining without
sending a duplicate GOAWAY on a later pause or terminal shutdown). Terminal
`start()` supersedes an active pause (preserving closed admissions when entered
from `Paused`, while keeping today's late-arrival GOAWAY grace when entered
from `Active`). Proven on simulated time (`kio::clock::sim`).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ make
`moq_net::server::Admission` and `moq_relay::shutdown::Trigger` themselves
reversible with `pause()` / `resume()` (rejected: adding a separate
`Relay`-only standby handle beside `shutdown::Trigger`).

- **Single lock for pause and admission state (`REVIEW.md` -> State)**:
  - Never update `Trigger`'s pause state and `Admission`'s state under two
    separate locks (which lets concurrent `pause()` / `resume()` calls from
    cloned `Trigger` handles interleave and leave `Trigger` active while
    `Admission` stays paused). Drive the `Admission` transition inside
    `Trigger`'s single `send_if_modified` lock (or make `Admission`'s single
    locked enum the sole source of truth for pause state and generation).
- **`moq_net::server::Admission` (`rs/moq-net/src/server.rs`)**:
  - Model admission state as one enum (`Active | Paused | Draining { admitting: bool } | Closed`)
    guarded by one lock:
    - `enter()` admits in `Active` and in `Draining { admitting: true }`, and
      returns `None` in `Paused`, `Draining { admitting: false }`, and
      `Closed`.
    - `pause()` transitions `Active -> Paused` without closing the underlying
      `kio::Producer` when `active` reaches 0.
    - `resume()` transitions `Paused -> Active`, re-opening `enter()` (no-op in
      `Active`; rejected once terminal `Draining`/`Closed` has begun).
    - `drain()` / `poll_close()` remain terminal, closing the `kio::Producer`
      permanently once `active == 0`: from `Active` it enters
      `Draining { admitting: true }` so late arrivals (cached DNS resolves,
      pool aliases) keep receiving the documented GOAWAY and remaining grace
      period until the relay empties; from `Paused` it enters
      `Draining { admitting: false }` so the paused admission cutoff stays in
      force.
  - **Promoting pre-pause admissions into `Serving`**: a transport admitted
    just before `pause()` can finish SETUP after `pause()` starts. Let
    `Observer::serve` adopt/transfer the connection's already-held `Admitted`
    guard rather than calling `Admission::enter()` a second time while
    `Paused`, preserving the `Serving::_active` invariant without rejecting
    already-admitted handshakes.
- **Separate terminal vs pause signals (`rs/moq-relay/src/shutdown.rs`, `cluster.rs`, `relay.rs`)**:
  - Keep `Observer::started()` and `Observer::deadline()` strictly
    **terminal-only** (`Stopping`), so cluster background tasks that treat them
    as process exit (token rotation at `cluster.rs:2365`, remote dial loops at
    `cluster.rs:2485,2509`, and link loops) never exit permanently on `Paused`.
  - Add a separate pause observation signal (`Observer::pause_state()` carrying
    `Active | Paused { generation, started, deadline }`):
    - Cluster dial loops observe the pause signal to hold redials while
      `Paused` and resume dialing on `resume()`; token rotation ignores it.
    - `Trigger::pause(timeout: Duration)` sends an **untimed** GOAWAY
      (`Goaway::new()`, never arming `Session::goaway`'s un-cancellable
      per-session timeout timer) to non-exempt accepted sessions and ordinary
      dialed cluster links, tracks per-session `goaway_sent: bool`, and lets
      the relay enforce `deadline` strictly while that pause `generation` stays
      active without exiting `Relay::run` or closing listeners.
    - **Exempt internal peer listener**: exempt internal peer links (such as a
      cross-generation handoff peer link) arrive on a dedicated internal
      listener given its own `Admission` that `pause()` does not touch (only
      terminal `Stopping` drains it), so an incoming or redialing cross-slot
      link is never refused at transport accept before identity is known, and
      is exempt from `Paused` GOAWAY and the pause cutoff.
    - **Non-exempt drain completion**: expose pause drain-completion from the
      relay's tally of **non-exempt** open sessions (not raw `Admission.active`,
      which includes exempt links and transport handshakes), resolving once
      every non-exempt session has left.
    - **Post-`resume()` GOAWAY behavior**: `Session::goaway` can only be sent
      once per session (`Error::Duplicate` on a second call) and `moq-lite-07`
      peers keep a GOAWAY'd session's routes demoted. Therefore:
      - Sessions and dialed links that already received a pause GOAWAY remain
        marked as draining after `resume()`, and are not force-closed at the
        cancelled pause deadline.
      - On `resume()`, dialed cluster loops open fresh replacement neighbor
        links and retire the GOAWAY'd links so peers immediately receive
        non-demoted routes.
      - On a later `pause()` or terminal `start()`, any still-open session with
        `goaway_sent == true` skips calling `Session::goaway` a second time and
        simply enforces the new deadline locally.
    - `Trigger::start()` (existing terminal shutdown) transitions
      `Active | Paused -> Stopping` and supersedes any active pause.
- **Public API**: additive methods on `moq_net::server::Admission` (`pause`,
  `resume`) and `moq_relay::shutdown::Trigger`/`Observer` (`pause`, `resume`,
  non-exempt pause-idle wait, pause signal, and exempt internal listener
  admission). No wire change.
- **Tests (`kio::clock::sim`)**:
  1. `pause(timeout)` refuses new public sessions, admits a new or redialing
     link on the exempt internal listener, sends untimed GOAWAY to external
     sessions, force-closes an external session ignoring GOAWAY at `timeout`,
     and resolves non-exempt drain completion while keeping `Relay::run`,
     listeners, token rotation, and the exempt internal peer link open.
  2. A transport admitted right before `pause()` finishes SETUP after `pause()`
     and promotes its `Admitted` guard cleanly into `Serving`, keeping
     non-exempt drain completion held until it leaves.
  3. `pause(timeout)` followed by `resume()` re-opens admissions, keeps a
     still-connected GOAWAY'd session alive past the cancelled deadline,
     admits fresh external sessions, dials fresh replacement cluster links
     while retiring GOAWAY'd ones, keeps token rotation alive, and handles a
     second `pause()` or terminal `start()` on an already-GOAWAY'd session
     without hitting `Error::Duplicate`.
  4. Concurrent `pause()` / `resume()` calls from cloned `Trigger` handles
     never leave `Trigger` and `Admission` out of sync.
  5. Calling `resume()` after terminal `start()` is rejected; terminal
     `start()` from `Active` keeps admitting late arrivals with GOAWAY until
     empty, while terminal `start()` from `Paused` keeps refusing new arrivals.
