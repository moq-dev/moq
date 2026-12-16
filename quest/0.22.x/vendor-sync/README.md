# [M] Vendored code has every upstream fix it needs

## Goal

Once per release cycle, before the breaking cut that requires this epic, every library vendored into moq-dev/moq, plus
the UniFFI generator forks, is compared against its upstream
from the last checked commit. Useful fixes and features are ported or planned,
each library records the newest upstream commit checked, and code vendored
since the last run gets its own child.

## Plan

Narrowed 2026-11-29 (maintainer, /quest-plan): the media crates useful
without MoQ move to moq-dev/kodecs ([kodecs](https://github.com/moq-dev/moq/blob/326b407b560d8cbdfafae1b7416aadc0ddf24f41/quest/m2/kodecs/README.md)),
and each one's child here moves with it; the rule below still holds for the
rest. rml moved first (2026-11-30): its last-checked head and the
recurring check are in moq-dev/kodecs's `quest/m1/kodecs-rtmp-upstream.md` and
`kodecs-rtmp`'s crate doc.

Decided 2026-10-30 (maintainer). moq vendors upstream code in-tree rather than
keeping forks in separate repositories, and cargo-deny cannot see an advisory
in vendored code, so checking upstream is recurring work. One questline covers
it, with one child per upstream, so the children run in parallel.

Each child, each run:

- Compare upstream's default branch, plus its security advisories, against the
  last checked commit its Plan names.
- Port an XS security or correctness fix with its regression test in the
  child's PR, or record why it does not apply. Plan anything larger, and any
  upstream feature worth having, with `/quest-plan` as a follow-up. Skip
  dependency bumps.
- Record the newest upstream commit checked where the next run will look: an
  `Upstream` section in the vendored crate's README (or module doc), or the
  child's Plan for code outside this repository. When a child completes before
  re-creation, move its checked heads and next-run decisions into this Plan.
  Step 2 re-creates completed children from those records too.

This README's own work, once every child has merged:

1. Scan the tree for code vendored since the last run: new crates or modules
   whose README, Cargo description, or module doc says forked, vendored, or
   ported from an upstream, any `LICENSE`, `PATENTS`, or `Copyright` notice
   carried from another project, and any new `git` dependency or flake input
   pointing at a fork. Each one gets a child in the next run, starting from its
   vendored commit. Code whose upstream is gone or frozen (moq-tokio's
   `quic::web`, from moq-dev/noq) is listed in the README it lives in and
   gets no child.
2. Re-create the questline per [Recurring audits](/quest/README.md): `quest rm`
   this epic and create a fresh one in the next-cycle holding milestone (such
   as `0.24/vendor-sync/`, never `quest mv`), whose children each require that
   milestone's `cycle-cut.md` (such as `/quest/0.24/cycle-cut.md`), so the next
   run becomes ready once that cut rolls the questline into its additive
   milestone, once per release cycle. Every child keeps its Goal and carries
   forward its last checked commit and what this run learned (what to check
   first, what was ruled out).
3. Drop a child whose code was deleted or whose upstream stopped mattering,
   saying why in the PR.

Only `/quest-delete` ends the recurrence.

The 2026-11-05 scan found two new upstreams, each now a child: WebRTC
(kongest's GoogCC) and SCReAMv2 (kongest's `scream`).
moq-audio's NetEq time stretch port, once part of the WebRTC child, was
replaced by a stretch written from its published description. kongest's Cubic came from
quinn and stays with the quinn child.

The WebRTC child completed 2026-12-14 ([moq-dev/moq#11790](https://github.com/moq-dev/moq/pull/11790)).
Its Goal is for kongest's GoogCC to carry every applicable upstream fix with
its test. Start at `992bc4b5de` in `rs/kongest/src/gcc/mod.rs`. Clone
`https://webrtc.googlesource.com/src` (Gitiles history needs a login) and diff
`modules/congestion_controller/goog_cc`, `api/transport`, `api/units`,
`modules/pacing` and `modules/remote_bitrate_estimator`. Preserve per-send ALR
rounding, the 1 Mbit/s start and restarted probe clusters unless upstream
fixes their causes. Check whether the [uplink bake-off](/quest/0.24/quic-realtime.md)
kept GoogCC before re-creating this child. No WebRTC audio code remains.

Since `556f7eec27`, ported packet-feedback startup pacing (`58a1c6d24a`).
The remaining changes and the [Chrome security notices](https://chromereleases.googleblog.com/)
showed no other applicable fix:

- `15e289eca6`, `b693d56705` already hold. `received_with_send_info` excludes
  ambiguous times before delay, probe and RTT estimation. `f2a0a603e9` and
  `aca54d3c4d` handle same-SSRC retransmissions. QUIC never reuses packet
  numbers and the port never erases a recorded loss on receipt.
- `fbbec28adf` changes route notifications. A path change rebuilds our controller.
- `1908620670`, `4e54e7227e`, `1ee212df21`, `8f9eeaa466` and `66d9a12aae`
  affect receiver feedback generation and stats. QUIC supplies ACKs directly.
- `8cc2c3a77e`, `065b5665b4`, `c4f645eb2b` and `8dcb8a415f` affect the RTP
  router and queued pacer. Neither is ported, nor is TURN (`a3ebada8c6`).

The SCReAMv2 child completed in [moq-dev/moq#11761](https://github.com/moq-dev/moq/pull/11761).
Its Goal: port every queue-delay target fix with a test or record why it
does not apply, and update the checked heads in `rs/kongest/src/scream.rs`.

Decided 2026-12-14 (afk, /quest-afk): resume from draft-ietf-ccwg-rfc8298bis-screamv2-03
and EricssonResearch/scream `master` at [`eef9e367`](https://github.com/EricssonResearch/scream/commit/eef9e3672347a2f8bcdbfe2015cf42f4a20fe825).
Compare `code/ScreamV2Tx.cpp` and the draft separately. The reference already
had jitter filtering at the previous baseline and uses different tuning
(30 ms sampling cap and 200 RTTs after congestion versus 25 ms and 100 in
the draft). Keep draft constants. Draft -03 counts delay backoff as congestion
and already matches our two-datagram minimum. Keep taking `scl_t` after
reduction as its comment suggests. Track the lowest window across reductions
as the reference does. Skip L4S, competing-flow compensation including
experimental adaptive targets, media queues and RTCP parsing (QUIC supplies
feedback). Drop this child if the realtime bake-off removes SCReAMv2.

The quinn child completed 2026-12-13 ([moq-dev/moq#11594](https://github.com/moq-dev/moq/pull/11594)).
Its checked heads (quinn `main` through `d20d5fbe`, `0.11.x` through
`71e4f567`, [quinn#2481](https://github.com/quinn-rs/quinn/pull/2481) at
`0ebaf7e2`, and the BBR3 reference heads) and every disposition are in
`rs/kuic/README.md`'s `Upstream` section, which the next run starts from. Its
Goal: kuic, kuic-sock's `udp`, moq-tokio's `quic::driver`, and kongest's Cubic
and BBR3 carry every security and correctness fix quinn landed since the last
sync. Settled: the hard fork never merges upstream (maintainer, 2026-10-27),
and compatibility with quinn's API is not a goal, so a fix is ported to the
fork's shape (maintainer, 2026-11-18). Learned: a fix is often already held, so
check the fork's code first; a fix to quinn's `Endpoint::client` or `server`
lands in `kuic_sock::bind`, and a congestion or pacer fix in `rs/kongest`; most
of `0.11.x` backports `main`, so compare its commits by subject. Ruled out:
quinn's batched `read_datagrams` (`2697de1e`) waits on
[slab-pooled zero-copy kuic](/quest/m4/relay-fast-path/quic-engine.md).

The UniFFI child ([moq-dev/moq#11805](https://github.com/moq-dev/moq/pull/11805))
checked the following heads and public advisories on 2026-12-14. Repeat until
[the exporter switch](/quest/0.23/ffi-exporter.md) lands, then drop this child.
Port needed fixes to the corresponding `kixelated` fork, update the pins
(`rs/uniffi-bindgen/Cargo.toml` and `Cargo.lock` for Mozilla, `flake.nix` and its
listed copies for Go and C++), diff regenerated bindings, run each wrapper's
check and `just test interop --all`. Carry each fix into the exporter quest.
[rust2 removed its UniFFI fork](https://github.com/kixel-ai/rust2/pull/690).

| Upstream | Pin | Head checked |
|---|---|---|
| mozilla/uniffi-rs | `a9921d39b` (base `v0.32.2`) | [`584e99cf`](https://github.com/mozilla/uniffi-rs/commit/584e99cffb10f9c2a40b61f4b50ef3ee97dba2ff) |
| NordSecurity/uniffi-bindgen-go | `v0.10.0-kixelated.3+v0.32.0` | [`0b7fb4ce`](https://github.com/NordSecurity/uniffi-bindgen-go/commit/0b7fb4ceef12021bd7f790cc516fa9133e001813) |
| livekit/uniffi-bindgen-cpp | `v0.11.0-kixelated.8+v0.32.2` | [`20bef754`](https://github.com/livekit/uniffi-bindgen-cpp/commit/20bef754391023df147267482513c35120dee343) |

Go and C++ were unchanged and had no advisories. For Mozilla's
[GHSA-mrxp-mvfr-53r7](https://github.com/mozilla/uniffi-rs/security/advisories/GHSA-mrxp-mvfr-53r7),
[kixelated/uniffi-rs#2](https://github.com/kixelated/uniffi-rs/pull/2) keeps
Kotlin wrappers reachable through JNA handle cloning on Android API 26+
and the JVM. Keep the explicit close guard too. The 0.32 contract stays
until a coordinated upgrade. Recheck the crates.io runtime for the
[async destructor](https://github.com/mozilla/uniffi-rs/commit/74db9d799e43afe3a319980218ea4c8143caa2d6)
and [panic payload](https://github.com/mozilla/uniffi-rs/commit/aba8ff347b15c3630a136ed56b3405e04ae8d129)
fixes, both later than 0.33.0. No known MoQ destructor needs a runtime fork.
Recheck skipped changes if MoQ starts exporting borrowed byte slices,
foreign-implementable traits, custom types, dollar-bearing defaults, recursive
enums or renamed types. The Android nullability fix needs the newer status
buffer. The parser, JNI backend, mutable bytes and library-mode removal
belong to a generator redesign.

Out of scope: forks moq no longer consumes (moq-dev/quiche, moq-dev/noq,
kixelated/cros-codecs, kixelated/openh264-rs, kixelated/fflate, and
kixelated/goog_cc, now in-tree as kongest's `gcc`), the
`@kixelated/libavjs-webcodecs-polyfill` npm fork js/hang uses (maintainer,
2026-10-30: its upstream has not changed since 2025-07), and `@moq/libav`,
which builds pinned upstream libav.js, ffmpeg, and opus releases unmodified.

Public API: none expected; a ported fix that changes one says so. Wire: QUIC
behavior follows quinn's fixes.

## Related

- [Dependency audit](/quest/0.24/audit-deps.md) - covers crates cargo-deny can see
