# [L] API shape review before the cut

## Goal

Every public API added or changed since the last release, in Rust, JS, the
FFI, and every binding, has been reviewed for a better shape, and each change
the maintainer approves is filed by kind for the first cut whose phase permits
it to land (deferring wire or combined API+wire changes found during an
optional mid-cycle API cut to the wire/cycle cut unless the maintainer converts
that cut).

## Plan

Recurs once per API or wire cut (decided 2026-10-19; per breaking cut
2026-11-09). The [release cut](/quest/m3/release/cut.md) re-creates this quest
when the maintainer names the next API or wire cut, so the PR finishing this
run adds no successor.
Record what this run learned (inventory method, findings, what to check first)
in the cut's PR notes or a follow-up quest, so the next run starts from it.
Only `/quest-delete` ends the recurrence.

Starts now as an interim pass and is re-checked once m2 lands (decided
2026-12-02, below), so the APIs it reviews are the ones that ship; the cut
waits for it. API shape is the maintainer's call (decided 2026-10-19), so this
run changes no code. Inventory the diff against the last published version
by running `just api-diff`
locally against `main`, and
hand diff the surfaces it cannot see. For each export that is awkward, judge it
against AGENTS.md's Public API rules: names mirrored across languages, no
callbacks or 4+ args, misuse unrepresentable, private until a consumer needs
it; and REVIEW.md's "Return what callers use" for every returned enum. Propose 2-3 shapes with a recommendation, ask the maintainer, and file
each approved change as a quest (in m2 before the `0.22.0` cut; after `0.22.0`,
filed by kind in m1 internal, m2 additive public API, or m3 breaking API/wire
per [quest/README.md](/quest/README.md)) targeting the first cut whose phase
permits it to land (so during an optional mid-cycle API cut, a wire-changing or
combined API+wire change defers to the wire/cycle cut unless the maintainer
converts that cut). Reserve `Required` links on a cut for follow-ups in the
same or an earlier milestone (as [quest/README.md](/quest/README.md) requires);
for an on-demand `m1` API cut whose approved API breaks sit in `m3`, record a
`## Waiting` / readiness check on the active review or `/quest/m1/release/cut.md`
verifying those named `m3` follow-ups have landed before cutting, never an
`m1 -> m3` `Required` link.
Model items only the built-in sessions use stay private
([moq-dev/moq#6747](https://github.com/moq-dev/moq/pull/6747)); this review judges the shape of what ships.

This run's first pass, ahead of m2 (2026-11-07, maintainer, /quest-plan):
an audit of `release` (a005c7ad9a) against `main` (a9d7925123) plus the open
quests. `just api-diff` gave the mechanical inventory; nine read-only
reviewers (net model, net session, transport, media formats, native media,
apps, JS core, browser media, bindings) scored 127 clusters out of 10 for
performance, usability, testability, and future fit, and searched for
consumers in this repository and its downstream applications. Mean 6.9; three
clusters were restrictive (the native playout clock, JS duration units, and
moq-video's environment knobs). Its approved changes are m2 quests
(route-roles, js-time-types, mux-sync, no-sentinels, video-devices,
gateway-ingest (landed), and the api-shape epic (landed)),
two m1 quests, and plan edits. Check first, next run: surfaces `just
api-diff` cannot see (GStreamer properties, CLI flags and env, MIGRATE drift)
and publish versions of packages exempt from the cut's version. `just
api-diff` compares against this repository's `release` branch, which never
held `@moq/qmux`, so compare `js/qmux`'s candidate API against npm's newest
`@moq/qmux` (0.3.6 on 2026-12-01, from moq-dev/web-transport) by hand. `just api-diff` already
compares the Rust `qmux` crate against crates.io's newest `qmux` (0.7.0 on 2026-12-01, also from
web-transport). Run
this comparison only after both web-transport publishers are frozen
([qmux-js-retire](/quest/m3/release/qmux-js-retire.md),
[qmux-rs-retire](/quest/m3/release/qmux-rs-retire.md)), so the newest is
the last; if a freeze lands later, repeat it.
This comparison belongs to the post-m2 re-check, over what changed since.

The [feature review](/quest/m3/release/feature-review.md)'s first pass
(2026-11-14) found exports whose consumer never came or whose premise was
later removed; judge each here. Recommended: drop each unless a consumer turns
up.

Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit): ✅ every
unused public item is removed or hidden before the cut, in
one sweep per area (done in m2), each re-checked for a
downstream caller first (rejected: judging them after m2 lands). That audit
re-read this list, so it is settled:

- moq-ffi's `MoqTrackProducer::largest` and `MoqBroadcastConsumer::closed`
  stay: both have callers (the first pass's claim fell on a re-read).
- The byte-stream rung of `MoqMediaProducer`'s simulcast ladder stays:
  removing it changes `lower`'s type in every binding again.
- `moq_mux`'s `set_wait` folded into `Delay`: a hole is waited for
  `Delay::min`, and native audio states its live estimate there.
- `Rendition::applied()` and `moq_video::encode::Applied` stay: the media
  sweep found moq.pro's transcode bench reading them. kuic-sock's ICMP error
  queue and `qmux::Config::fixed_receive_window` went in the transport sweep,
  [moq-dev/moq#8957](https://github.com/moq-dev/moq/pull/8957).
- Already gone: `TcpTls::new`
  ([moq-dev/moq#8852](https://github.com/moq-dev/moq/pull/8852)), and the
  `p2p` and `stun` features
  ([moq-dev/moq#8771](https://github.com/moq-dev/moq/pull/8771)).

What that audit learned, for the run after m2 and the next cut's:

- `just api-diff` lists breaks only for Rust, and nothing for a surface it
  marks `new`. Most of what the audit changed was in surfaces never
  published, whose whole API is free to change: diff their source by hand.
- Ask of each export who calls it outside its crate and tests, with the
  grep in the finding: the sweep's four children list what had none. Kixel
  and moq.pro pin `main` and call API nothing here does, so check them too.
- Shapes that recurred: a sentinel inside a value (a huge number for "no
  limit", a null that means zero in one record and unlimited in another),
  a closed enum the bindings switch over exhaustively, two names for one
  thing across Rust and JS, and a config key the code reads in two places.
- Judge what is absent as well: a missing piece that would break the shape
  when added later (a listing with no kind, a catalog with one version for
  every entry) is cheaper now than a removal is later.

Decided 2026-12-02 (maintainer, /quest-run): ✅ this review no longer waits on m2: it runs now as an interim delta pass over what has landed, so findings surface while the lite-07 proofs (cache-gap-soundness (finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)), range-accounting (settled in [moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447))) still gate the freeze. Its PR stays draft with a `## Waiting` item on m2 and the cut's other code-changing Required quests finishing, then re-checks everything in scope that landed after this pass (the interim `main` SHA recorded in its PR), whichever milestone it is in, before the cut (rejected: waiting for all of m2 before starting; dropping the post-m2 re-check).

Interim checkpoint (2026-12-02): [main at eb929f283b](https://github.com/moq-dev/moq/commit/eb929f283b5061855c1fd82f7a6f47b75c9c16b5).
[The draft review](https://github.com/moq-dev/moq/pull/10380) records the
inventory. For the final pass, start
the source diff at this commit, rerun the published-baseline comparison,
and include work from every milestone. Check GObject property read/write
round trips, SDK convenience signatures, proc-macro source and Linux-only
exports by hand. On macOS, an empty `moq-uring` Rustdoc surface compares
equal even across changes to the Linux API. Compare the renamed
`kuic-sock` to the published `moq-sock` source. Compare both QMux
packages to their final registry baselines after both publishers freeze.

Second interim checkpoint (2026-12-03): [main at 480f1cb712](https://github.com/moq-dev/moq/commit/480f1cb712b7dfef5811ae0f783a9b89fcca3433).
The draft review covers everything through it, and pre-reviewed the last m2
API PRs (abort_at, claim identity, cache-gap soundness, lite-05/06 FETCH
removal). The final pass starts its source diff here instead. `kodecs-*`
crates now publish from moq-dev/kodecs, so `just api-diff` here no longer
sees VA-API or H.265: review their API in that repository.

Third interim checkpoint (2026-12-04): [main at b0205e40a2](https://github.com/moq-dev/moq/commit/b0205e40a20cc13829bcb27f2934605775f4fd5c).
All of the 2026-12-03 decisions except 2 landed as decided (decision 2 is in
[moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)); the draft
review records the evidence and the new findings. The final pass starts its
source diff here, reruns `just api-diff`, and re-reads #10492 and
[moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446) as they land:
#10492 settled on `finish`/`finish_at` plus a hard-stop `abort(err)`, so its
cutoff API (`abort_at`, `cutoff()`, `SUBSCRIBE_ABORT`) never ships.

The [maintainer's December 2 decision](https://github.com/moq-dev/moq/pull/10380#issuecomment-7362170249)
approved five changes before 0.22.0. The [m2 planning PR](https://github.com/moq-dev/moq/pull/10396)
assigns the implementation work.

- In `gst-idle-timeout`, `moqsink` and `moqsrc` expose one nullable
  duration. Unset keeps per-transport defaults, `none` disables the local
  timeout, and an explicit duration applies to both. Saving and restoring a
  preset must preserve all three states.
- In `binding-route-identity`, an optional stable-identity record pairs
  ID and epoch in the FFI and wrappers so callers cannot supply an epoch
  alone. C takes a pointer or NULL and preserves zero-initialized defaults.
- In `room-metadata-serve`, `Metadata.serve(broadcast, { user, preview })`
  returns a closable publication handle. `Local` registers it with its effect.
- In `kodecs/kaapi`, remove the positional VA-API encoder config constructor
  during the crate move. Use the existing config literal so each integer
  argument is named at the call site.
- In `e2ee-credential-key`, group the Rust key ID and secret in one named
  key record for rotation. Use the config constructor
  `Config::new(profile, context, key)`.
