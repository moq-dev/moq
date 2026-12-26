# [L] Adapt publisher encoder bitrate over a configured target latency

## Goal

Allow a publisher in both JS (`@moq/net`, `@moq/publish`) and Rust (`moq-net`, `moq-mux`, `moq-video`) to configure an opt-in target latency (defaulting to `0`, preserving today's live-edge behavior) so the video encoder holds full quality through any uplink dip whose backlog can still arrive within that target latency, lowers bitrate only when a viewer at the target latency would otherwise miss media, and recovers once the rolling window clears.

Boundaries and non-goals:
- Opt-in only via a separate configured publisher option defaulting to `0`; do not derive the target from viewer `Max Age` demand, and do not add a knob to `moq_mux::rate::Policy`.
- When a positive target latency is configured, live-edge viewers may see extra latency or skips during a dip while viewers at the target latency keep full quality.
- Audio ([adaptive-opus-bitrate.md](/quest/0.22.x/adaptive-opus-bitrate.md)) stays unaffected and keeps its existing reservation and priority.
- Simulcast rendition shedding is out of scope for v1.
- Wire: none.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14218](https://github.com/moq-dev/moq/issues/14218)):
1. ✅ **Opt-in trade-off**: expose a separate configured publisher option defaulting to `0` (a zero/near-zero target preserves today's live-edge behavior; a positive target holds full quality through any dip whose backlog can still arrive within that target, accepting that live-edge viewers may see extra latency or skips during a dip).
2. ✅ **Configured target only (default zero)**: do not derive the target from viewer `Max Age` demand (a single history/recorder reader counts as unlimited and would disable adaptation).
3. ✅ **Measure first**: before implementing, measure whether older groups actually yield to newer groups in Chromium's WebTransport send buffer (`js/net/src/priority.ts` sets `sendOrder`, but browser send-buffer yielding under backlog is unproven); re-plan if Chromium does not yield.
4. ✅ **Scope and coordination**:
   - Sequence after [Clear the backlog queued when an uplink drops](/quest/0.22.0/budget-raise-rate-while-draining.md), making its queued-group reset on a drop respect the configured target latency.
   - Change **both** `Budget` and the video encoder in JS (smoothing only the encoder will not work because `Budget` already cuts the grant), add unacknowledged-bytes visibility to `moq_net::session::Stats` (`#[non_exhaustive]`) so Rust and JS share test vectors, and add shaped-uplink tests verifying audio ([adaptive-opus-bitrate.md](/quest/0.22.x/adaptive-opus-bitrate.md)) is unaffected.
   - Keep as a separate additive publisher option (not an extra knob in `moq_mux::rate::Policy`, respecting [publish-abr-rendition-chaining.md](/quest/0.23/publish-abr-rendition-chaining.md)), and leave simulcast rendition shedding out of v1.

Verified state on `origin/main` (`476f2aeecf`):
- `js/net/src/connection/reload.ts:590,608-622`: `Reload` creates one `Budget` per session and feeds its output into the single `Allocator` shared by every encoder on that connection.
- `js/net/src/connection/budget.ts:9,33,69-164`: `Budget` backs off once more than `TARGET` (`50 ms`) of standing queue is observed across `WINDOW` (`500 ms`) using `Egressed` (`delivered` / `outstanding` in `js/net/src/egress.ts:10-15`), then climbs back at `GROWTH` (`8%/s`) until past the link's last rate.
- `js/net/src/priority.ts:53-56,114-242`: `Priority` assigns per-group `sendOrder` values so newer groups outrank older groups within the same track priority, but Chromium send-buffer preemption of already-queued older streams is not yet proven.
- `js/publish/src/video/encoder.ts:53-99,127-130,911-948`: `Video.Encoder` (`#runResolved`) targets `Math.min(bitrate, grant)` (`line 943`), applying grants immediately in quantizer mode and at the next retune/keyframe in constant mode.
- `rs/moq-mux/src/rate.rs:17-29,50-75,149-366`: `moq_mux::rate::Control` applies every drop past its 5% `HYSTERESIS` deadband immediately and climbs back at 25%/s (`RAMP = 4 s`), with `Policy` intentionally omitting deadband/ramp knobs.
- `rs/moq-video/src/encode/producer.rs:19-56`: `Options` (`#[non_exhaustive]`) receives a `moq_net::bandwidth::Allocator`, not raw `Session` stats.
- `rs/moq-net/src/session.rs:139-203,406-423`: `moq_net::session::Stats` (`#[non_exhaustive]`) is sampled by the `Session` driver alongside `send_bandwidth()` / `allocator()` (wired via `moq_net::transport::Metrics` in `rs/moq-net/src/transport/boxed.rs:866-932`), and has no unacknowledged-bytes field yet.

### 1. Measure Chromium send-buffer yielding first

- Before modifying `Budget` or the encoders, run a shaped-uplink measurement in Chromium with a standing multi-group backlog to verify whether older lower-`sendOrder` group streams actually yield to newer higher-`sendOrder` group streams in the browser send buffer.
- If Chromium does not yield (older queued groups stall newer groups at the live edge), stop and re-plan before implementing the target-latency window.

### 2. Unacknowledged-bytes visibility in Rust (`rs/moq-net`)

- Add an additive `Option<u64>` unacknowledged-bytes field to `#[non_exhaustive] moq_net::session::Stats` (`rs/moq-net/src/session.rs:139-203`), plumbed from `moq_net::transport::Metrics` (`rs/moq-net/src/transport/boxed.rs:866-932`), matching the semantics of JS `Egressed.outstanding` (`js/net/src/egress.ts:10-15`).
- Because the `Session` driver already samples `Stats` when producing `send_bandwidth()` / `allocator()` (`rs/moq-net/src/session.rs:406-423`), the Rust rolling-window budget reads this unacknowledged-bytes count directly inside the session's bandwidth pipeline without needing to route raw `Stats` into `moq_video::encode::Options`.

### 3. Rolling-window target-latency adaptation (`js/net`, `js/publish`, `rs/moq-net`, `rs/moq-mux`)

- **Connection-level additive publisher option (default `0`):**
  - Because `Budget` (`js/net/src/connection/reload.ts:608`) and `Session::send_bandwidth()` (`rs/moq-net/src/session.rs:406`) govern one uplink queue shared by all senders on a connection, place the opt-in `targetLatency` / `target_latency` option (defaulting to `Duration.ZERO` / `Duration::ZERO`) on the publisher connection (`Reload` / `Budget` in `@moq/net` and `Client` / `Session` in `moq-net`, mirrored in `moq-tokio`), rather than per-encoder. This avoids conflicting targets across encoders sharing one `Budget` and keeps `moq_mux::rate::Policy` free of extra knobs (respecting [publish-abr-rendition-chaining.md](/quest/0.23/publish-abr-rendition-chaining.md)).
  - Do not derive the target from viewer `Max Age` demand.
- **Joint `Budget` + encoder adaptation:**
  - Update **both** `Budget` (`js/net/src/connection/budget.ts`) and `Video.Encoder` (`js/publish/src/video/encoder.ts`), and the matching Rust session bandwidth budget driving `send_bandwidth()` / `Allocator`, so `Budget` does not cut the grant prematurely while the encoder absorbs a dip within the target latency.
  - Expose the connection's configured `targetLatency` to `Video.Encoder` via the `Bandwidth` handle/reservation so `Video.Encoder` coordinates its overrun/drop behavior and [budget-raise-rate-while-draining.md](/quest/0.22.0/budget-raise-rate-while-draining.md)'s queued-group reset with the exact same target latency (resetting queued groups on an uplink drop only once they can no longer arrive within the configured target latency).
  - Adapt over a rolling window of the configured target latency: compare encoded/owed bytes against bytes the link actually delivered across the window, treating app-limited intervals as a lower bound rather than true link capacity.
  - Lower the bitrate only when the standing backlog can no longer be delivered inside the target-latency window, and recover as the window clears once the link returns.
  - At target latency `0` (default), preserve today's live-edge reaction (`50 ms` `Budget` queue target / immediate drop).
  - Leave simulcast rendition shedding out of v1 and keep audio encoders unaffected.

### 4. Verification

- **Shared deterministic test vectors (Rust and JS on a manual clock):**
  - A dip shorter than the target latency (on a link with room to catch up) changes no bitrate, and the backlog arrives within the target latency.
  - A lasting drop brings the bitrate down to the link rate within about one window.
  - A zero / near-zero target adapts as fast as today.
  - After the link recovers, bitrate recovers within about one window.
  - App-limited intervals do not falsely drag down the measured link capacity.
- **Shaped-uplink end-to-end tests:**
  - Verify a viewer at the target latency misses nothing during a short dip while live-edge behavior matches the measured opt-in trade-off.
  - Verify audio ([adaptive-opus-bitrate.md](/quest/0.22.x/adaptive-opus-bitrate.md)) is unaffected under the shaped uplink.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: additive connection-level publisher target-latency option (defaulting to `0`) in JS (`@moq/net`, exposed to `@moq/publish` via the bandwidth handle) and Rust (`moq-net`, mirrored in `moq-tokio`), plus an additive `#[non_exhaustive]` unacknowledged-bytes field on `moq_net::session::Stats`. Wire: none.

## Required

- [Clear the backlog queued when an uplink drops](/quest/0.22.0/budget-raise-rate-while-draining.md) - queued-group reset on uplink drop must respect the configured target latency

## Closes

- [#14218](https://github.com/moq-dev/moq/issues/14218)

## Related

- [Follow bandwidth grants by default in Opus encoders](/quest/0.22.x/adaptive-opus-bitrate.md) - audio stays unaffected under shaped-uplink video target-latency tests
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md) - sole-viewer feedback caps can reuse the same target-latency window
- [Chain browser video renditions for ABR step-down and recovery](/quest/0.23/publish-abr-rendition-chaining.md) - keep target latency as a separate publisher option, not an extra knob in `Policy`, with simulcast shedding out of v1
