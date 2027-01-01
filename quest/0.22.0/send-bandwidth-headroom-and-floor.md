# [M] Reserve send-bandwidth headroom in Allocator and lower Policy default floor

## Goal

Reserve 20% transport and burst headroom (`0.8` margin) in probed send-side
`moq_net::bandwidth::Allocator` registries while scaling the allocator's
reservation-derived probe target up (`ceil(sum(ceilings) / 0.8)`) so
unconstrained encoders still reach 100% of their configured ceiling (while
unprobed connections keep `1.0x` grants so they never spiral downward or cap
at 80%), and lower `moq_mux::rate::Policy::new`'s default minimum floor to
`(max / 20).min(64_000)` (`<= 64 kbps`, capped at JS `Budget`'s `LEAST = 64_000`
bps without raising the floor for small tracks) so single-track publishers do
not exceed sub-400 kbps links.

Non-goals: double-discounting receive-side `Viewers` (which already applies
`MARGIN = 0.8` in `rs/moq-watch/src/select.rs`), nested sub-allocators, or JS
`Budget` (which manages its own standing-queue backoff in
`js/net/src/connection/budget.ts`); adaptive encoder resolution scaling
(tracked in [moq-dev/moq#15159](https://github.com/moq-dev/moq/issues/15159));
adding new knobs or changing public Rust/FFI method signatures; or changing
wire formats.

## Plan

Imported 2027-01-01 from
[moq-dev/moq#15155](https://github.com/moq-dev/moq/issues/15155).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15155`): ✅ place the `0.8`
headroom margin and reciprocal `ceil(sum(ceilings) / 0.8)` probe-target scaling
in `moq_net::bandwidth::Allocator` (not inside `moq_mux::rate::Policy`) AND
lower `moq_mux::rate::Policy::new`'s default `min` floor to `<= 64 kbps`
(rejected: putting headroom inside `moq_mux::rate::Policy`, which would fail to
scale the connection probe target and miss non-`Policy` callers; leaving `min =
max / 10` at 398 kbps for 720p).

### Verified root causes on `origin/main`

- **100% raw-rate target with no transport/burst headroom**:
  - `rs/moq-net/src/model/bandwidth.rs:1120-1123`: `Registry::target()` returns
    raw `self.reserved` (the sum of track ceilings), and `Plan::divide`
    (`:1498-1522`) divides 100% of the raw transport `estimated_send_rate`
    across reservations.
  - `rs/moq-net/src/session.rs:995-1002, 1152-1178`: `Probing` reads
    `bandwidth.target()` and feeds `max(local, peer)` to `sender.set_target`,
    which `rs/moq-tokio/src/quic/driver/connection.rs:213-214` passes to
    `conn.inner.set_probe_target(...)`.
  - Because single-track publishers target 100% of raw QUIC
    `estimated_send_rate` (`tr_rate = 733–773 kbps` -> `enc_target = 689–713
    kbps` + `51 kbps` Opus + ~8–10% QUIC/UDP/IP overhead ≈ `800 kbps` into a
    `700 kbps` pipe on `low-bw`), send-buffer backlog grows over every GOP until
    each new keyframe preempts the previous group's tail (`628–750 ms` p95,
    `13.9%` freeze).
  - By contrast, receive-side `rs/moq-watch/src/select.rs:15, 45-53, 223-229`
    already pairs `MARGIN = 0.8` with `ceiling = (bitrate as f64 / MARGIN).ceil()`
    so unconstrained viewers still reach their top rendition.
- **Hard 10% floor exceeds sub-400 kbps links**:
  - `rs/moq-mux/src/rate.rs:48-100, 238-295`: `Policy::new(max)` (`:84`) sets
    `min = max / 10`. For 720p (`typical_bitrate = 3,978,544 bps`), `min` is
    `398 kbps`. During `bufferbloat/cellular-deep`'s `300 kbps` dip, the
    encoder clamps at `398 kbps` (`450+ kbps` with Opus) into a `300 kbps`
    link, driving latency to `2000 ms` and `27.2%` freeze.
  - Meanwhile, JS `Budget` (`js/net/src/connection/budget.ts:35`) uses
    `LEAST = 64_000` bps (`64 kbps`).

### Design and required invariants

1. **Send-side `0.8` headroom and reciprocal probe target in `Allocator`
   (`rs/moq-net/src/model/bandwidth.rs`)**:
   - **Gate headroom on active nonzero probing**: apply the `0.8` (`4/5`)
     headroom margin inside send-side `Allocator` (`Plan::divide` /
     `Grants::slice` at `:1351-1365, 1498-1522`) **only while the registry is
     probed with a nonzero effective probe target** (`registry.probes > 0` and
     `registry.target() > Rate::ZERO`, i.e., not overridden to `Some(Rate::ZERO)`).
     Invalidate/re-divide cached `Plan` state whenever probe activity or the
     target override toggles (e.g., bump `registry.generation` in `target()`,
     `Target::drop()`, and `retarget()`).
     - Why: only a probing connection can lift an app-limited estimate to
       `ceiling / 0.8`. On unprobed transports such as TCP/WebSocket (`qmux`,
       whose `RateFilter` at `rs/qmux/src/socket/native.rs:24-38` only lets an
       app-limited sample raise the estimate), on `Allocator::new` without a
       probing session, or after `Allocator::set_target(Some(Rate::ZERO))`
       (where KBR's `update_max_bw` at `rs/kongest/src/bbr3/mod.rs:886-912`
       ages an app-limited estimate down as `E -> 0.8E -> 0.64E -> ...`),
       discounting by `0.8` would permanently cap unconstrained encoders at 80%
       or spiral them down toward the floor. Leaving unprobed reservations at
       `1.0x` preserves full ceiling on unprobed links and also prevents nested
       `Allocator::new(reservation.consume())` sub-allocators (which carry no
       probing `Target` and divide an already-allocated `Share`) from
       double-discounting to `0.64`.
   - When active probing applies, `Allocator` divides `0.8 * raw_estimate`
     across raw track ceilings, keeping `Session::send_bandwidth()` raw,
     keeping audio/video priority and max-min fair shares exact, covering
     `moq-video`, `moq-audio`, `moq-cli`, `moq-ffi`, and `libmoq` uniformly,
     and avoiding double-discounting JS's standing-queue `Budget`.
   - Scale `Allocator`'s reservation-derived probe target (`Registry::target`
     at `:1120-1123`) up to `ceil(sum(ceilings) / 0.8)` using exact integer
     arithmetic (`(self.reserved * 5).div_ceil(4)` saturating to `u64::MAX`),
     which guarantees that an estimate at the exact probe target always grants
     `>= reserved` (`(target * 4) / 5 >= reserved`) with no floating-point
     off-by-1 shortfall, so unconstrained encoders still reach 100% of their
     configured ceiling.
   - **Scope strictly to `Allocator`, never `Viewers`**: `Viewers`
     (`rs/moq-net/src/model/bandwidth.rs:942-1046`) shares `Divider`/`Registry`
     internally and already has `MARGIN = 0.8` + `bitrate / MARGIN` applied in
     `rs/moq-watch/src/select.rs:15, 45-53, 223-229`. Leave `Viewers` grants
     and `Viewers` PROBE targets completely unscaled (so `Viewers` is never
     double-discounted to `0.64` and `Viewers::MAX_TARGET` accounting stays
     unchanged).
   - **Preserve explicit target overrides**: keep `Allocator::set_target(Some(t))`
     (`:647-653`) verbatim without multiplying `t` by `5/4` (for example,
     `Some(Rate::ZERO)` disables probing and switches grants back to `1.0x`).
   - Preserve exact behavior across `Allocator::lowest` and `Allocator::adopt`
     (`Session::allocator`, `Server::with_allocator`), and update doc comments
     in `rs/moq-net/src/model/bandwidth.rs`.
2. **Lower `Policy::new` default minimum floor (`rs/moq-mux/src/rate.rs`)**:
   - Lower `Policy::new(max)` (`rs/moq-mux/src/rate.rs:80-88`) from `max / 10`
     to `(max / 20).min(64_000)` (`5%` of `max`, capped at `64 kbps` matching
     `js/net/src/connection/budget.ts:35`'s `LEAST = 64_000` bps). Using
     `(max / 20).min(64_000)` lowers 720p (`3.98 Mbps`) from `398 kbps` to
     `64 kbps` while never raising the floor above today's `max / 10` for
     small rungs (for example, a `350 kbps` lowest simulcast rung drops from
     `35 kbps` to `17.5 kbps` instead of jumping up to `64 kbps`).
   - Update `Policy`'s doc comments (`:56-59, 79-86`) to match the new default
     floor, leaving `Policy::boundary()` (`:93-99`) and audio's explicit
     `policy.min` overrides (`rs/moq-audio/src/encode/capture.rs:189-197`)
     untouched.
3. **Audit callers, tests, benches, and sibling quests**:
   - Review and update all callers, tests, and benches that assert raw grants,
     raw probe targets, or `min = max / 10`:
     - `rs/moq-net/src/model/bandwidth/tests.rs`
     - `rs/moq-net/benches/bandwidth.rs:355-391, 668-700, 923-931`
     - `rs/moq-net/src/client/tests.rs:800-857`
     - `rs/moq-net/src/server/tests.rs:374-377`
     - `rs/moq-tokio/tests/integration/local_reader.rs:100-120`
     - `rs/moq-mux/src/rate.rs` (unit/proptest suite) and
       `rs/moq-mux/src/container/producer.rs:2507`
     - `rs/moq-video/src/encode/producer.rs:346-351, 741, 992-996` (plus
       `producer/test.rs` and `capture/tests.rs`)
     - `rs/moq-audio/src/encode/capture.rs:186`
     - `rs/moq-cli/src/publish/file.rs:573`
     - `rs/moq-ffi/src/bandwidth.rs:286-297` (and `rs/moq-ffi/src/test/`)
     - `rs/libmoq/src/bandwidth.rs:504-515` (and `rs/libmoq/src/test.rs:3523`)
     - `rs/moq-gst/src/sink/{imp/test,request_pad}.rs`
   - **Update sibling quests in the implementation PR** (kept out of the
     add-only planning PR to avoid merge conflicts; both targets are blocked
     behind `0.22.0`):
     - Update [publish-abr-rendition-chaining.md](/quest/0.23.x/publish-abr-rendition-chaining.md)
       (`js/publish/src/rate.ts` spec, currently `Math.floor(max / 10)`) to
       mirror the new default floor `Math.min(Math.floor(max / 20), 64_000)` so
       JS never reintroduces the `398 kbps` 720p floor.
     - Add an explicit requirement in
       [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (which
       currently lists deleting `rs/moq-net/src/{model,lite,ietf}` without
       naming `model/bandwidth.rs`) that `model/bandwidth.rs`, its send-side
       probed `0.8` headroom / `ceil(reserved / 0.8)` probe-target scaling, and
       its tests survive the `0.23` cutover intact.

### Verification

- **Deterministic unit and simulation tests** (with negative controls failing
  without the fix):
  - `rs/moq-net/src/model/bandwidth/tests.rs`:
    - Probed unconstrained publisher: probe target equals
      `ceil(sum(ceilings) / 0.8)` and an estimate at that probe target grants
      100% of every track's ceiling (including non-multiple-of-4 bitrates
      verifying exact `div_ceil` rounding).
    - Probed constrained publisher: grants sum to `<= 0.8 * raw_estimate`,
      reserving 20% headroom while preserving audio priority over video.
    - Unprobed connections (`Allocator::new` without a probing `Target`, a
      session without a `Probe` sender such as `qmux`/TCP/WebSocket, and
      `Allocator::set_target(Some(Rate::ZERO))`) divide `1.0x` of the estimate
      so they never cap at 80% or spiral downward; toggling probing on/off or
      toggling `set_target(Some(Rate::ZERO))` updates active grants cleanly.
    - Nested `Allocator::new(reservation.consume())` dividing a parent
      reservation's slice does not double-discount to `0.64`.
    - Explicit nonzero `Allocator::set_target(Some(t))` overrides remain
      unscaled.
    - `Viewers` grants and PROBE targets remain completely unscaled (`1.0x`, no
      double-discounting).
  - `rs/moq-mux/src/rate.rs` and `rs/moq-video/src/encode/producer/test.rs`:
    - Simulcast `Policy::boundary()` disable/resume transitions still keep 20%
      wire/burst headroom and recover cleanly to 100% ceiling when probed up to
      `ceil(sum(ceilings) / 0.8)`.
    - Single-track 720p (`~3.98 Mbps` ceiling) drops cleanly below `300 kbps` on
      a `300 kbps` link (`64 kbps` floor) instead of clamping at `398 kbps`,
      small rungs (`350 kbps` ceiling) drop to `17.5 kbps` (`max / 20`) instead
      of rising above `35 kbps`, and a `700 kbps` probed link leaves 20%
      headroom (`~560 kbps` total media budget).
- Run `just rs fast moq-net`, `just rs fast moq-tokio`, `just rs fast moq-mux`,
  `just rs fast moq-video`, `just rs fast moq-audio`, `just rs fast moq-ffi`,
  `just rs fast libmoq`, `just rs fast moq-cli`, and `just ci`.

Public API: none (behavior change in probed `Allocator` margin/probe target and
`Policy::new` default `min` floor; no signature break). Wire: none.

## Closes

- [#15155](https://github.com/moq-dev/moq/issues/15155)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - must preserve `model/bandwidth.rs`, its headroom/probe-target scaling, and its tests across cutover (update in this quest's implementation PR)
- [Chain browser video renditions for ABR step-down and recovery](/quest/0.23.x/publish-abr-rendition-chaining.md) - JS counterpart rate-control policy (`Policy::min` default must be updated from `max / 10` to `min(max / 20, 64_000)` in this quest's implementation PR)
- [Adapt publisher encoder bitrate over a configured target latency](/quest/0.23.x/encoder-target-latency.md) - interacts with publisher bandwidth grants and target-latency windows
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23.x/feedback-bitrate-adaptation.md) - composes `Allocator::capped` with send-side `Allocator`
- [moq-dev/moq#15159](https://github.com/moq-dev/moq/issues/15159) - sibling adaptive resolution downscaling follow-up for constrained uplinks
