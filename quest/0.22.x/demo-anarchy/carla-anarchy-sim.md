# [M] CARLA simulator blended-anarchy control and per-driver status

## Goal

Replace CARLA's single-driver lease, gear-shift interlock, takeover brake-hold,
and latched e-stop in `demo/carla/sim` with blended multi-driver anarchy that
averages active drivers' inputs, expires each driver independently, and echoes
every active driver's live inputs and acknowledgement sequence on `status`.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan`):

- ✅ Blended anarchy: average active drivers' inputs and echo per-driver inputs
  on `status` (rejected: last-input-wins steal; keeping the single-driver lease).
- ✅ Remove the takeover brake-hold, manual gear interlock, and latched E-STOP
  so driving works like a game with WASD (rejected: keeping latched E-STOP).
- ✅ Add per-driver `drivers` map on CARLA `status` alongside legacy fields for
  mixed-version compatibility.

### Control gate (`demo/carla/sim/moq_carla_sim/drive.py`)

- Track active driver runs `(driver_id, identity)` (with their latest sanitized
  `DriveState` and `sequence`, preserving insertion order) instead of a single
  `_driver` lease. Cap active drivers per truck (e.g. 16) so an untrusted
  publisher announcing many paths cannot grow `status` unboundedly; refuse new
  driver runs once the cap is reached.
- Remove `_can_shift` (gear interlock) and `_takeover_pedals` (takeover
  brake-hold): drivers immediately actuate in whatever gear they request.
- Compute `accepted` from active drivers:
  - When **zero** drivers are active: `DriveState.stopped()` (`has_driver=False`).
  - When **exactly one** driver is active: pass that sole driver's sanitized
    `DriveState` through unchanged (preserving single-driver identity, including
    overlapping steering-wheel throttle + brake pedals).
  - When **two or more** drivers are active, blend their inputs:
    - `steering`: arithmetic mean of active drivers' `steering`, clamped to
      `[-1.0, 1.0]`.
    - Signed longitudinal demand per driver: `+throttle` (`FORWARD`),
      `-throttle` (`REVERSE`), `0.0` (`NEUTRAL`), plus `brake`.
    - Compute `avg_drive` (mean signed demand) and `avg_brake` (mean `brake`):
      - If `abs(avg_drive) > avg_brake`:
        `throttle = clamp(abs(avg_drive) - avg_brake, 0.0, 1.0)`, `brake = 0.0`,
        `gear = Gear.FORWARD if avg_drive > 0 else Gear.REVERSE`.
      - Else if `avg_brake > 0`: `throttle = 0.0`,
        `brake = clamp(avg_brake, 0.0, 1.0)`, `gear = Gear.NEUTRAL`.
      - Else (coasting / cancelling forward+reverse): `throttle = 0.0`,
        `brake = 0.0`, `gear = Gear.NEUTRAL`.
- Stop latching E-STOP: `estop` and `reset_estop` commands remain parsed without
  error for older clients, but `estop` does not latch `estopped = True`, does
  not add its sender to active drivers, and does not create or refresh any
  watchdog deadline (so an older client pressing E neither freezes the truck
  nor holds a slot open). An old tab cannot reset an unconfirmed stop with
  R. Release control and wait for the safety command to time out before
  retaking control. This clears the local latch without a false worker echo.
- Allow `driver_left` and per-driver `watchdog_expired` (carrying the expired
  driver run's `(driver_id, identity)`) to remove only that specific driver run,
  returning the truck to Traffic Manager autonomy via `world.release()` once the
  last active driver leaves or expires.

### Session & status contract (`publish.py`, `runtime.py`, `world.py`)

- Add per-driver watchdog deadlines (`COMMAND_TIMEOUT = 1.0s`) and per-driver
  `media_pipeline` entries in `TruckSession` (replacing the single `_deadline`
  and single-holder `holds()` checks) so one driver timing out evicts only that
  driver.
- Allow any active driver to request `respawn`, revoking **every** active driver
  run and returning the truck to a free spawn point under autonomy. Update
  `_publish_telemetry`'s stuck-truck watchdog to revoke all active driver runs
  too (not just a single `holder`) so another driver's in-flight heartbeat
  cannot reclaim the fresh spawn.
- Extend `Status` and `status_payload` additively (keeping all existing fields
  intact):
  - `drivers`: `{ driver_id: { "steering", "throttle", "brake", "gear", "sequence" } }`
    for every active driver (axes rounded to 3 decimals like `measured`; `{}`
    when none), grouping membership, input, and acknowledgement sequence in one
    record.
  - Keep legacy top-level fields populated for mixed-version compatibility:
    `accepted` (blended state), `driver` (the **earliest-joined still-active**
    driver ID, omitted when none, so an existing web client holding control does
    not release when a second driver heartbeats), `sequence` (that earliest
    driver's sequence, omitted when none), `estopped: false`, `autonomy`,
    `media_pipeline`, `pose`, `measured`, `motion`, `collision`, `map`, and
    `location`.
  - A legacy player joining second still contributes input but shows the
    earliest driver's ID and disables Reset until it becomes the earliest
    active driver. Reload with the updated player for shared-driver labels
    and Reset while driving concurrently.
- Update `world.py` actuation/docstrings as needed (no takeover brake-hold;
  autonomy disengages as soon as any active driver sends input and resumes via
  `release()` when none remain).
- Update and expand unit tests across `demo/carla/sim/tests/` (`test_drive.py`,
  `test_publish.py`, `test_runtime.py`, `test_world.py`) for single-driver
  passthrough (including overlapping wheel pedals), multi-driver blending,
  driver cap, per-driver watchdog expiry, stuck-truck revoking all drivers,
  direct gear changes, non-latching `estop` without watchdog refresh, and
  per-driver `drivers` status payloads (with stable earliest-active legacy
  `driver`).
- Verify with `just carla check` (note: do not edit `demo/carla/web/`,
  `demo/carla/README.md`, or `doc/bin/demo.md`, which the sibling web quest
  owns).

Public API: none (`demo/carla/sim` is a private demo worker).
Wire: additive `drivers` map (carrying axes, gear, and `sequence`) on CARLA's
demo `status` JSON track. Legacy players can read it with the limits above.

## Related

- [CARLA WASD and remote-driver visuals](/quest/0.22.x/demo-anarchy/carla-wasd-and-visuals.md) - web player consuming `drivers` and `sequences`
- [MoQ Boy per-player input visuals](/quest/0.22.x/demo-anarchy/boy-remote-visuals.md) - sibling demo
- [moq.dev demo update](https://github.com/moq-dev/moq.dev/issues/368)
