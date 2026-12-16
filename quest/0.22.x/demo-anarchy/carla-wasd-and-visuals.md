# [M] CARLA game-like WASD controls and remote-driver visuals

## Goal

Make `<moq-carla>` (`demo/carla/web`) drive like a game with auto-centering,
auto-reversing WASD + Space hold-to-brake (no manual gear shifting, takeover
brake-hold, or E-STOP UI), and render clear shared-anarchy visuals showing when
other people are controlling trucks and what steering/pedal inputs they are
sending.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan`):

- ✅ Blended anarchy on CARLA: multiple drivers control a truck concurrently and
  each viewer sees every active driver's live inputs from `status.drivers` (with
  fallback to `status.driver` + `status.accepted` on older workers).
- ✅ Remove E-STOP UI/key and takeover brake-hold; use `Space` as hold-to-brake
  and keep Reset (respawn) and steering-wheel support (rejected: keeping E-STOP
  button/key).

### Game-like WASD input (`demo/carla/web/src/input.ts`, `truck.ts`, `player.ts`)

- Rewrite keyboard integration in `applyKeys` (keeping the 3-argument signature
  `applyKeys(current, held, dt, telemetry?)` backwards-compatible for external
  callers, with optional 4th parameter `{ speed?: number; gear?: Gear }` from
  measured status):
  - `A`/`D` (`ArrowLeft`/`ArrowRight`): responsive steering slew (~2.2–2.5/s)
    that **auto-recenters** toward `0` (~3.0/s) when neither key is held. Drop
    `C` recenter.
  - `Space`: hold-to-brake (cuts throttle to `0`, ramps brake quickly to `1`;
    releasing returns brake to `0`).
  - `W`/`ArrowUp`: if currently moving in reverse (`gear === "reverse"` and
    `speed > 0.5` m/s), brake until near-stopped; otherwise switch to
    `"forward"`, clear brake, and ramp throttle quickly (~2.5/s) toward `1`.
  - `S`/`ArrowDown`: if currently moving forward (`gear === "forward"` and
    `speed > 0.5` m/s), brake until near-stopped; otherwise switch to
    `"reverse"`, clear brake, and ramp throttle quickly (~2.5/s) toward `1`.
  - No longitudinal key held: coast smoothly back to `throttle = 0, brake = 0`.
  - Note: return `DriveState` (including `gear`) from `applyKeys` (or have
    `stepDrive` apply the returned `gear`) while removing manual `G`/`Space`
    gear cycling.
  - **Legacy-worker gear-shift guard**: when `status.drivers` is absent (an
    older worker enforcing the brake + zero-throttle gear interlock), hold
    throttle at `0` with brake applied in the target gear until
    `status.accepted.gear` matches the target gear, so `W`/`S` never accelerate
    in the wrong direction during mixed-version rollout. When `status.drivers`
    is present (new worker), shift immediately without braking.
- Change `takeoverState` to coast smoothly (`throttle: 0, brake: 0`) instead of
  latching `brake: 1`.
- Auto-release control after a short idle period (~3 s) when no drive input is
  active so an idle viewer never dilutes active drivers' averaged inputs and an
  empty truck hands back to autonomy cleanly. Define active input by **held
  state**, not movement delta: keyboard has any drive key held, or (when the
  steering wheel owns control) any wheel axis is away from rest (`steering != 0`,
  `throttle > 0`, or `brake > 0`) so steady pedal/steering input never counts as
  idle.
- Remove E-STOP UI and keybindings (`E`, `R`, red `E-STOP`/`STOP` buttons in
  cards, hover previews, and calibration modal). Remove the wheel E-STOP
  binding and calibration step too. Ignore any saved `estop` button mapping
  while preserving the rest of the wheel profile. Keep a conditional
  `"Clear stop"` button shown **only** when a legacy worker reports
  `status.estopped === true` so mixed-version deploys stay recoverable.
- Keep steering-wheel (Gamepad API) support in `wheel.ts` working cleanly.
- Update `Truck` (`demo/carla/web/src/truck.ts`):
  - Add optional `drivers` (`z.record(z.string(), DriverEntrySchema)` where each
    entry extends `DriveStateSchema` with `sequence: z.optional(z.number())`) to
    `TruckStatusSchema` in `schemas.ts`. Normalize older snapshots once
    (mapping `status.driver` + `status.accepted` + `status.sequence` into the
    same per-driver record shape).
  - Measure control RTT from the driver's normalized entry `sequence` so every
    concurrent driver gets accurate RTT.
  - Update `#runLease` so holding control checks whether `id` is in the
    normalized `drivers` map, allowing concurrent drivers without releasing each
    other while still releasing when the server revokes a run on respawn.
  - Allow `respawn()` whenever this player is actively driving (`active` and
    present in the normalized `drivers` map).

### Remote-driver & anarchy visuals (`drivers.ts`, `guides.ts`, `player.ts`, `hint.ts`, `style.css`, `preview.ts`)

- Add a pure helper module (`demo/carla/web/src/drivers.ts` + unit tests) that
  normalizes active drivers from `status.drivers` (falling back once to
  `status.driver ? { [status.driver]: { ...status.accepted, sequence: status.sequence } } : {}`),
  partitions into `self` vs `others`, assigns each remote driver a deterministic
  high-contrast color (distinct from local cyan `#50c8ff` and measured white
  `#ffffff`), and derives readable active input chips (`W`, `S`, `A`, `D`,
  `BRAKE`, `REV`) from each driver's `DriveState`.
- **Map pins**: visually distinguish trucks driven by other people (distinct
  amber/orange highlight + driver-count badge) vs driven by you vs autonomous,
  and qualify shared/anarchy control in the map footer/controls copy.
- **Hover previews**: show a live driver badge (e.g., `"1 driver"` / `"2 drivers
  · Anarchy"`) when human drivers are controlling the truck.
- **Focused view & video overlay (`guides.ts`, `player.ts`)**:
  - Draw each remote driver's requested steering guide rails in their assigned
    color (dashed) alongside the truck's white solid measured rails and your
    cyan dashed rails, plus colored pedal request markers on the Throttle/Brake
    meters and an updated `.guide-key` legend (`Measured`, `You`, `Others`).
  - Replace plain `"Manual"` / raw hex `"Driven by <id>"` with clear shared
    status (`"Autonomous"`, `"You're driving"`, `"Another player driving"`,
    `"Anarchy · You + N others"`) and a compact live remote-input HUD strip
    showing each active remote driver's colored dot and live input chips.
  - Update `hint.ts`, `player.html` footer, `preview.ts` (include a truck with
    remote drivers active so `?preview` exercises the visuals),
    `demo/carla/README.md`, and `doc/bin/demo.md` (which currently describes
    exclusive single-driver control).
- Verify with `bun test` and `bun run check` in `demo/carla/web`, plus
  `just check`.

Public API: none (`@moq/demo-carla` is private; keeping `applyKeys`'s 4th
telemetry parameter optional avoids breaking sibling apps that import source
modules directly from a submodule checkout).
Wire: consumes additive optional `drivers` map on CARLA's demo `status` JSON
track, falling back cleanly on older workers.

## Related

- [CARLA simulator blended anarchy](/quest/0.22.x/demo-anarchy/carla-anarchy-sim.md) - worker publishing `drivers` (with per-driver `sequence`)
- [MoQ Boy per-player input visuals](/quest/0.22.x/demo-anarchy/boy-remote-visuals.md) - sibling demo
- [moq.dev demo update](https://github.com/moq-dev/moq.dev/issues/368)
