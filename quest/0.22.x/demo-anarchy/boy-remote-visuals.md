# [M] MoQ Boy per-player input status and shared-control visuals

## Goal

`rs/moq-boy` publishes each active player's currently held buttons on the
`status` track, and `demo/boy` visibly qualifies shared anarchy control and
renders other players' live inputs on both the game grid and the expanded view
(degrading cleanly against older `moq-boy` servers).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan`):

- ✅ Add an optional per-viewer `inputs` map to `rs/moq-boy`'s `status` track
  and fall back cleanly when absent on older servers (rejected: frontend-only
  diffing of `status.buttons` against local keys, which cannot show simultaneous
  same-button presses or per-player identity/counts).

### Server (`rs/moq-boy`)

- Derive `PartialOrd, Ord` on `Button` in `rs/moq-boy/src/emulator.rs` (keeping
  canonical `Button::ALL` order) and add `Emulator::viewer_buttons(&self) ->
  BTreeMap<ViewerId, Vec<Button>>` returning only viewers currently holding at
  least one button, with each button list sorted deterministically so `moq_json`
  merge-patch diffs stay minimal.
- Add `pub inputs: BTreeMap<crate::input::ViewerId, Vec<Button>>` to `Status` in
  `rs/moq-boy/src/status.rs` (always serialized as an object like `latency`, so
  merge-patch removes individual released viewers rather than toggling the whole
  field) and populate it in `rs/moq-boy/src/main.rs` alongside sorted
  `status.buttons`. Keep `buttons` and `latency` unchanged for backwards
  compatibility.
- Add unit tests covering `Emulator::viewer_buttons` (multiple viewers holding
  overlapping buttons, release, viewer disconnect, reset) and `Status` JSON
  serialization.

### Web UI (`demo/boy`)

- Add `inputs: z.optional(z.record(z.string(), z.array(z.string())))` to
  `GameStatusSchema` in `demo/boy/src/schemas.ts`.
- Add a pure helper module (`demo/boy/src/players.ts` + unit tests) that, given
  `status`, `viewerId`, and local `heldButtons`:
  - Assigns each remote player ID a deterministic high-contrast color (distinct
    from local accent `--boy-accent`).
  - Splits per-button state into `selfPressed` and `otherPlayers` (IDs + colors
    pressing that button). When `status.inputs` is absent (older server), avoids
    flashing a solo player's own key release as a remote press during one RTT
    (e.g., only attributing `status.buttons` outside `heldButtons` to a remote
    player when `otherPlayers > 0` and outside a brief local-release grace
    window, or rendering a generic shared-active state).
  - Produces the active remote-player list (`{ id, color, buttons }[]`) and
    player counts (total active players vs other players).
- Update `Game` (`demo/boy/src/game.ts`) only additively (for example exposing a
  reactive signal for local held buttons while preserving `KEY_MAP`,
  `heldButtons`, `sendButtons`, `status`, and `viewerId` for external consumers).
- Visuals in `demo/boy/src/ui/`:
  - **Grid card (`GameCard.tsx`)**: show when others are playing (player badge
    plus a compact live remote-button chip/bar when other players are actively
    pressing buttons, so activity is visible before clicking in).
  - **Expanded view (`Controls.tsx`, `GameCard.tsx`, `StatsPanel.tsx`)**:
    - Clearly qualify shared anarchy mode (e.g., an anarchy/shared-control pill
      showing solo vs `+N other players` with colored player dots).
    - Visually distinguish **other players' presses** from **your presses** on
      the D-pad, A/B, and Start/Select buttons (distinct remote-player color
      ring/glow + badge when others hold a button, and dual highlight when both
      you and others hold the same button).
    - Render a compact live remote-input strip showing each currently pressing
      remote player's color dot and button icons/labels in real time.
- Verify with `cargo test -p moq-boy --features openh264`, `bun test` and
  `bun run check` in `demo/boy`, and `just check`.

Public API: none (`moq-boy` is `publish = false`, `@moq/demo-boy` is private).
Wire: additive optional `inputs` field on `moq-boy`'s demo `status` JSON track.

## Related

- [CARLA simulator blended anarchy](/quest/0.22.x/demo-anarchy/carla-anarchy-sim.md) - sibling demo server change
- [CARLA WASD and remote-driver visuals](/quest/0.22.x/demo-anarchy/carla-wasd-and-visuals.md) - sibling demo UI change
- [moq.dev demo update](https://github.com/moq-dev/moq.dev/issues/368)
