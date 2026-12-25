# Probe up to a target bitrate

## Goal

A session occasionally probes its connection up to a target bitrate, so the
congestion estimate can rise to fund what the session wants to send. A native
simulcast rendition stopped for lack of bandwidth can resume, and a viewer
capped by a small rendition can up-switch. It works with several broadcasts
on one connection, their targets summed transparently, and through origin
fan-out, each hop probing for itself. Our publishers and players set targets
by default; an application can override or disable them.

Non-goals: browser publisher padding probes (dropped 2026-12-07 when
`probe-padding` was deleted). Non-padding browser simulcast rendition chaining
and recovery is tracked separately in
[Chain browser video renditions for ABR step-down and recovery](/quest/0.22.x/publish-abr-rendition-chaining.md).

## Plan

Moved to m3 2026-11-12 (maintainer, /quest-audit): nothing left in it breaks, and its one child waits on Chrome, so the cut did not wait on it (browser padding probes were later deleted on 2026-12-07).

The estimators stop learning once a connection is app-limited. kuic's
BBR3 only raises `max_bw` from an app-limited sample above its current value;
while app-limited the estimate it reports ages every 3 s, so it falls to what
the flow still delivers but never rises past it (`update_max_bw` in
`rs/kongest/src/bbr3/mod.rs`). Chromium's QUICHE gates its BBR2 filter
the same way without the aging, and its Cubic estimate stops growing while the
sender isn't cwnd-limited. So after a rendition stops, the estimate settles at
or below the value that stopped it, and today nothing makes it rise: moq-net
advertises PROBE `Report` only.

Decided with the maintainer on 2026-10-17 (quest-plan on
[#5863](https://github.com/moq-dev/moq/pull/5863)), replacing that PR's
publisher-local padding handle:

- **One session target.** The session probes to the larger of its local
  target and the peer's PROBE target. PROBE `Increase` is the wire signal;
  retransmission or padding is the mechanism. The
  send target (`bandwidth::Allocator`'s reservations) owns the local half and
  viewer targets (`bandwidth::Viewers`, [moq-dev/moq#7090](https://github.com/moq-dev/moq/pull/7090)) the peer's.
- **Viewers are in scope.** The viewer up-switch joined the epic, since a
  viewer's target is the same session target sent the other way.
- **moq-net stays catalog-agnostic, and each hop is independent.** A relay
  never forwards a target upstream, and there is no per-track wire field.
  Every hop already runs its own congestion controller, so aggregating
  targets upstream would couple hops for no gain; a publisher learns what to
  fund from its own reservations, a viewer from its player.
- **Automatic, opt-out.** Our publishers (through their reservations) and
  players set targets by default, so probing works without an application
  knowing about it.
- **Native retransmits; browser padding dropped.** Where kuic sends, it
  resends in-flight data during BBR3's Startup and one ProbeBW_UP per probe
  wait ([moq-dev/moq#6635](https://github.com/moq-dev/moq/pull/6635)). Browser
  padding probes and JS rung disable were parked on 2026-11-06 and deleted on
  2026-12-07 (maintainer, `/quest-plan` backlog audit: padding was the wrong
  approach).

Decided with the maintainer on 2026-10-20:

- The send target, native probing,
  and the native publishers' rung disable
  moved to m1, so Rust, FFI, and OBS publishers recover a stopped rendition in
  the next breaking release. Their rung disable needs the target and native
  probing, not padding.
- Padding left lite-07 on 2026-11-16 (lite-07 froze with no Padding stream or
  datagram type), and the deferred `probe-padding` / `probe-rung-disable-js`
  quests were deleted on 2026-12-07. kuic with BBR3 is the only native backend
  with a probing hook; kuic under CUBIC has no sender, keeps `Report`, and
  never disables a rung.
- The target then split: m1 kept the send target native rung recovery needs,
  and viewer handles, viewer grants, the peer's PROBE target, and `Increase`
  landed in [moq-dev/moq#7090](https://github.com/moq-dev/moq/pull/7090).

Decided with the maintainer on 2026-11-03, in review of
[moq-dev/moq#7090](https://github.com/moq-dev/moq/pull/7090):

- **A local override covers local reservations only.** ✅ Keep the larger of
  the two targets: `Allocator::set_target(Some(0))` stops probing for this
  side's reservations, and the peer's PROBE target still sets how high to
  probe. Rejected: a local zero that also disables peer-driven probing.
- **Unencodable viewer targets are refused at the public API.** ✅ Viewer
  ceilings and overrides that would sum above 2^53 - 1 bps fail
  (`Error::BoundsExceeded` in Rust, `MoqError::OutOfRange` through moq-ffi, a
  `RangeError` in JS) and change nothing. Rejected: saturating the advertised
  target, which silently changes what an oversized target means.

This README's own work, once the children land:

- An end-to-end shaped-downlink test, at least nightly: a `@moq/watch` viewer on
  a small rendition up-switches through a relay when its downlink opens (the
  browser-padding uplink half was dropped on 2026-12-07 when `probe-padding` was
  deleted).
- Docs: probing is automatic and changes what a user would do (opt out,
  override a target), so describe it where bandwidth adaptation is already
  covered, editing the PROBE paragraph in `rs/moq-net/INTEROP.md` and the
  `doc/lib` pages rather than adding a page, unless the material outgrows
  them. Children keep their own API docs and drafts current inline.

## Related

- [Realtime uplink congestion control](/quest/0.24/quic-realtime.md) - a delay-based alternative to BBR3 on native uplinks; it must implement native probing to ship (decided 2026-10-25)
- [Chain browser video renditions for ABR step-down and recovery](/quest/0.22.x/publish-abr-rendition-chaining.md) - non-padding browser simulcast rung step-down and recovery
