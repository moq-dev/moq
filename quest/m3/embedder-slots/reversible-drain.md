# [M] Reversible admission pause and external-session drain on Admission and Trigger

## Goal

`moq_net::server::Admission` and `moq_relay::shutdown::Trigger` support a
reversible `pause(timeout)` / `resume()` lifecycle alongside existing terminal
`drain()` / `start()` shutdown, modeled as one enum behind one lock. Calling
`pause(timeout)` closes new external admissions, sends untimed GOAWAY to
external sessions and ordinary dialed neighbor links, and enforces the
`timeout` cutoff in the relay strictly for the active pause generation so
non-exempt sessions that outlast `timeout` are force-closed while `Relay::run`,
bound listeners, and designated exempt internal peer links stay alive. Calling
`resume()` cancels any active pause deadline (letting still-connected sessions
survive past the old deadline), re-opens `Admission::enter()`, and restores
dialed cluster links without restarting the relay; terminal `start()`
supersedes an active pause (preserving closed admissions when entered from
`Paused`, while keeping today's late-arrival GOAWAY grace when entered from
`Active`) and tears the relay down permanently. Proven on simulated time
(`kio::clock::sim`) across pause -> GOAWAY -> cutoff (with an exempt internal
peer link surviving past the cutoff), pause -> resume (connected sessions
survive past the old pause deadline, new sessions are admitted, and neighbor
dials are restored), and terminal `start()` from both `Active` and `Paused`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ make
`moq_net::server::Admission` and `moq_relay::shutdown::Trigger` themselves
reversible with `pause()` / `resume()` (rejected: adding a separate
`Relay`-only standby handle beside `shutdown::Trigger`).

- **`moq_net::server::Admission` (`rs/moq-net/src/server.rs`)**:
  - Model admission state as one enum (`Active | Paused | Draining { admitting: bool } | Closed`)
    guarded by one lock (per `AGENTS.md`):
    - `enter()` admits in `Active` and in `Draining { admitting: true }`, and
      returns `None` in `Paused`, `Draining { admitting: false }`, and
      `Closed`.
    - `pause()` transitions `Active -> Paused` without closing the underlying
      `kio::Producer` when `active` reaches 0; expose a non-terminal
      `poll_idle` / `idle()` wait that resolves when `active == 0` while paused
      so an embedder can observe drain completion without permanently closing
      admission.
    - `resume()` transitions `Paused -> Active`, re-opening `enter()` (no-op in
      `Active`; returns an error or `false` once terminal `Draining`/`Closed`
      has begun).
    - `drain()` / `poll_close()` remain terminal, closing the `kio::Producer`
      permanently once `active == 0`: from `Active` it enters
      `Draining { admitting: true }` so late arrivals (such as cached DNS
      resolves or pool aliases) keep receiving the documented GOAWAY and
      remaining grace period until the relay empties; from `Paused` it enters
      `Draining { admitting: false }` so the paused admission cutoff stays in
      force.
- **`moq_relay::shutdown::Trigger` and `Observer` (`rs/moq-relay/src/shutdown.rs`, `cluster.rs`, `relay.rs`)**:
  - Model shutdown/pause state as one enum (`Active | Paused { generation, started, deadline } | Stopping { started, deadline }`):
    - `Trigger::pause(timeout: Duration)` transitions `Active -> Paused` (or
      keeps an already active pause's deadline), calls `Admission::pause()`,
      sends an **untimed** GOAWAY (`Goaway::new()`, never arming
      `Session::goaway`'s un-cancellable per-session timeout timer) to external
      accepted sessions and ordinary dialed cluster links, and lets the relay
      enforce `deadline` strictly while that pause `generation` remains active,
      force-closing non-exempt sessions that outlast it without exiting
      `Relay::run` or closing listeners.
    - **Exempt internal links**: allow a relay embedder to mark a designated
      internal peer link (for example, a cross-generation handoff peer link) as
      exempt from `Paused` GOAWAY and the pause cutoff so it stays open across
      pauses and only drains on terminal `Stopping`.
    - `Trigger::resume()` transitions `Paused -> Active`, cancels the pause
      deadline, calls `Admission::resume()`, and signals dialed cluster links
      to reconnect. Because the pause sent an untimed GOAWAY and the relay's
      cutoff is bound to the active pause `generation`, any peer still
      connected when `resume()` fires is not force-closed at the old deadline,
      while peers that already chose to migrate leave naturally and newly
      arriving sessions and redialing neighbors after `resume()` are admitted
      cleanly.
    - `Trigger::start()` (existing terminal shutdown) transitions
      `Active | Paused -> Stopping` and supersedes any active pause.
- **Public API**: additive methods on `moq_net::server::Admission` (`pause`,
  `resume`, `poll_idle`/`idle`) and `moq_relay::shutdown::Trigger` (`pause`,
  `resume`, plus exempt link registration). No wire change.
- **Tests (`kio::clock::sim`)**:
  1. `pause(timeout)` refuses new external sessions, sends untimed GOAWAY, and
     force-closes an external session that ignores GOAWAY at `timeout` while
     keeping `Relay::run`, listeners, and an exempt internal peer link open.
  2. `pause(timeout)` followed by `resume()` (both before and after `timeout`)
     re-opens admissions, keeps a still-connected session alive past the old
     pause deadline, admits fresh external sessions unaffected by the earlier
     pause, and reconnects dialed cluster links.
  3. Calling `resume()` after terminal `start()` is rejected/ignored and never
     re-opens a stopping relay; terminal `start()` from `Active` keeps
     admitting late arrivals with GOAWAY until empty, while terminal `start()`
     from `Paused` keeps refusing new arrivals and completes terminal
     shutdown.
