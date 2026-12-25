# [S] Retain and resume full-size path check across second migration in kuic

## Goal

When a new address fails path validation in `kuic`, the connection falls back
to the last address it validated, even if that address's full-size path check
was still open, and resumes that full-size check cleanly.

## Plan

Root cause:

- In `rs/kuic/src/connection/mod.rs`, `received_path_response` (`:5000-5010`)
  marks `p.data.validated = true` on a short anti-amplification response and
  immediately opens a full-size path check
  (`p.data.challenge = Some(Challenge::new(...))` with `short: false`) with
  `PathTimer::PathValidation` armed.
- If the peer migrates to a second new address before that full-size check
  finishes, `migrate` (`:5226`) retains the previous address in
  `self.paths[path].prev` only when `prev.challenge.is_none()` (`:5275`).
  Because the open full-size check keeps `prev.challenge` as `Some(...)`,
  `migrate` discards the last validated address instead of retaining it,
  breaking the RFC 9000 requirement to fall back to the last validated path.
- Simply relaxing the `migrate` condition is not enough:
  - `migrate` (`:5280`) overwrites `prev.challenge = Some(Challenge::new(...))`
    for the previous-path probe and `received_path_response` (`:5015-5023`)
    clears `prev.challenge = None` on a previous-path response, which would
    lose whether `prev` still owes a full-size MTU check.
  - `fall_back` (`:5306`) unconditionally clears `p.data.challenge = None`,
    stops `PathTimer::PathValidation`, and calls `conn.on_path_up`, which would
    abandon an open full-size check instead of resuming it and its loss/timer
    accounting.
- Upstream `quinn` `main` (`quinn-proto/src/connection/mod.rs:3298`) has the
  same `prev.challenge.is_none()` pattern, so there is no upstream PR to port.

Implementation steps:

1. Track explicitly whether a validated path still owes a full-size MTU check
   (rather than overloading `challenge.is_none()` to mean both address
   validation and full-size MTU validation).
2. Update `migrate` (`rs/kuic/src/connection/mod.rs:5275`) to retain `prev`
   when `prev.validated` (and a remote CID is available), preserving its
   pending full-size check state across previous-path probing and
   `received_path_response` (`:5015-5023`).
3. Update `fall_back` (`rs/kuic/src/connection/mod.rs:5306`) so falling back to
   a validated path with an unfinished full-size check resumes the full-size
   `PATH_CHALLENGE` (`short: false`) and re-arms `PathTimer::PathValidation`
   using `self.validation_window(path)`, keeps `p.data.validated = true` so a
   timeout takes `validation_timeout`'s server `min_mtu` fallback (`:5030-5048`),
   preserves clean loss/timer accounting (`requeue_sent`, `recount_unacked`,
   `set_loss_detection_timer`), and defers `finish_validation` / `on_path_up`
   until the resumed full-size check completes or times out to `min_mtu`.
4. Document the carried divergence from upstream `quinn` in `rs/kuic/README.md`.
5. Add focused RFC edge-case regression tests (structured as kept RFC edge
   cases per `/quest/0.22.0/test-consolidation/kuic.md`) covering:
   - second migration while a validated address's full-size check is open, then
     validation failure on the second address falling back to the last
     validated address and completing its resumed full-size check;
   - fallback when the resumed full-size check times out (stepping down to
     `min_mtu` cleanly via `validation_timeout` without closing or dropping the
     path);
   - peer returning to the previous address before validation timeout while its
     full-size check is still pending.
6. Run `just bench-kuic count` alongside `just ci` to confirm no kuic
   landing-count regression.

Public API: none. Wire: none.

## Closes

- [#13802](https://github.com/moq-dev/moq/issues/13802)

## Related

- [Consolidate rs/kuic white-box and scenario tests onto sim, path_schedules, klaw, and Kani](/quest/0.22.0/test-consolidation/kuic.md) - keeps distinct RFC edge-case regression tests alongside simulator coverage
