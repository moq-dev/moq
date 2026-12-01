# [M] Migration audit of the breaking cut

## Goal

Before the breaking cut merges, every break it ships, including those in
surfaces `just api-diff` cannot see, has its
`MIGRATE.md` entry, and each entry states the net change from the last
published version.

## Plan

Recurs once per API or wire cut (decided 2026-11-09). The [release
cut](/quest/m3/release/cut.md) re-creates this quest when the maintainer
names the next API or wire cut, so the PR finishing this run adds no
successor. Only `/quest-delete` ends the recurrence.

Decided 2026-10-16 (maintainer interview); the diff tooling moved to its own
m1 quest on 2026-10-22.

- PRs into `main` no longer write `MIGRATE.md` entries (decided
  2026-10-23). Gather the breaks from `!` PRs: every `!` subject in
  `git log` since the `release` merge base, then each PR's Impact section
  for its migration note, since squash commits drop the PR body. The API-diff
  report catches breaks a PR left unmarked; a behavior break with no `!` stays
  with PR review.
- Each version-transition section, starting from the `## Unreleased`
  entries already on `main`, says how to migrate from the published
  version to the candidate (decided 2026-10-22, maintainer, from an external
  API audit). Collapse entries a later change reversed or reshaped (an API
  removed then reintroduced, a default changed twice) into the net change,
  and drop the intermediate history.
- Read the API-diff report's auto-trait changes too (added 2026-10-27).
  Restore an accidental loss at its source; otherwise the migration note says
  how to share the type instead.

### The 0.22.0 run: landed so far, then a delta pass

Decided 2026-11-30 (maintainer, via /quest-run): ✅ audit every break
already on `main` now, and leave this quest as the delta pass for the breaks
m2 still lands (rejected: waiting for m2 to finish). The landed-so-far pass
merged with [`/migrate-0.22/`](/migrate-0.22/README.md): it audited every
break through `18ec1af051` (761 PRs: 608 `!` and 153 unmarked candidates)
against `## Unreleased`, each PR's Impact section, and that day's
`just api-diff`, and wrote per package the corrections, the missing notes,
and a disposition of every break. It resolved every known drift item this
Plan listed through 2026-11-29 (`used` to `wanted`, the mesh and rind 0.3
entries, route keys, #5803, moq-archive's format versions, moq-webrtc,
moq-cli, moq-relay, moq-gst, the NixOS `cluster.connect` option, libmoq and
moq-c names), and [moq-dev/moq#6477](https://github.com/moq-dev/moq/pull/6477)'s
unmatched-name candidates, which the full api-diff pass subsumed. The Sync
losses it found accidental moved to
[restore-sync](/quest/m3/release/restore-sync.md).

The delta pass, once m2 has landed:

- Audit the breaks merged after `18ec1af051` the same way (each ledger
  file's brief is its `## Disposition` shape), and amend the ledger entries
  they overturn. Each ledger file's "Notes for the cut" names the entries
  open m2 work will touch, notably
  [net-and-clock](/quest/m2/api-audit/net-and-clock.md) (`moq_net::time` to
  `clock`, `Versions`, `Error` variants, `@moq/clock` `until()`), the
  `moq-sock` to `kuic-sock` rename, the kodecs crate moves (`kopus`,
  `moq-v4l`, `moq-nvenc`, the RTMP module), and kio: if kio 0.7.0 publishes
  before the cut, kio's baseline becomes 0.7.0.
- Write each package's transition section from its `## Unreleased` entries,
  the ledger's corrections and missing notes, and the Impact text its
  Disposition marks as covered by Impact, then delete `## Unreleased`. The
  Swift, Go, and Dart ledger sections replace their `## Unreleased`
  wholesale; Python and Kotlin rewrite theirs from the corrected entries,
  grouped by area. Retired packages (`moq-pattern`, `moq-flate`,
  `moq-binary`, and their npm counterparts) go under a "Retired packages"
  heading in moq-net's and `@moq/net`'s sections; the `nix` section goes in
  moq-relay's; the wire sections go in
  [the upgrade guide](/doc/setup/upgrade.md), which describes wire and
  format limits. Delete `/migrate-0.22/` in the same PR.
- Re-run the API-diff report on the cut PR and read the diff of the
  hand-written binding wrappers (`py/moq-rs`, `kt/moq`, `dart/moq`,
  `go/wrapper`, `swift`, `cpp/moq`, `cpp/obs`) and of each binary's flags,
  env vars, config keys, NixOS options, and GStreamer properties by hand, for
  the delta. Add this manual pass to RELEASE.md's Releases section, which
  already names the other sources.
- Compile-check the code in every `MIGRATE.md` section the cut ships against
  the candidate. Nothing else builds it, and the ledger's code was written
  without building.
- Required by the cut, after m2's breaking work has landed.

## Waiting

- Maintainer: A 0.22 relay closes a session whose token expired or is malformed with `EXPIRED_AUTH_TOKEN` (`0x18`) or `MALFORMED_AUTH_TOKEN` (`0x16`) on every version ([moq-dev/moq#6612](https://github.com/moq-dev/moq/pull/6612)), but released Rust and JS clients stop redialing only on `UNAUTHORIZED` (`0x2`), so until upgraded they keep redialing, bounded by backoff, with a refused token. Keep the new codes?
  - Keep them and document it in the upgrade guide (Recommended) - redials are bounded by backoff, and a per-version code mapping would put version branching in the relay's auth path
  - Close with `UNAUTHORIZED` on moq-lite before 07 - released clients stop at once, at the cost of a per-version mapping in moq-net and losing the expired/malformed distinction for them
- Maintainer: moq-ffi lost CMAF passthrough: [moq-dev/moq#6250](https://github.com/moq-dev/moq/pull/6250) made fMP4 import unwrap to the legacy container and added a CMAF selector, and [moq-dev/moq#6449](https://github.com/moq-dev/moq/pull/6449) removed the selector, so a binding user who republished CMAF fragments with moq-ffi 0.4.28 cannot in 0.22. Accept the loss?
  - Accept it and point the migration notes at the Rust importer and the `moq` CLI (Recommended) - no binding user has asked, and a selector can return additively later
  - Restore a CMAF passthrough selector in moq-ffi before the cut - keeps the capability, at the cost of a new API surface now
- Maintainer: libmoq is additive-only since [moq-dev/moq#9922](https://github.com/moq-dev/moq/pull/9922), but two later PRs break it against 0.6.27: [moq-dev/moq#9923](https://github.com/moq-dev/moq/pull/9923) renamed `moq_video_encoder_kind`, `MOQ_VIDEO_ENCODER_KIND_*`, and `.kind` to `..._backend` (source break, same ABI), and [moq-dev/moq#9965](https://github.com/moq-dev/moq/pull/9965) removed `moq_datagram.sequence`. Accept both?
  - Accept both and ship the ledger's notes (Recommended) - both structs already break at this cut (`gop` to `join_us`, `timestamp_us` to a pointer), so no 0.6 caller rebuilds for them alone, and the names match moq-ffi
  - Restore the `kind` spellings in libmoq - keeps the policy literal, but libmoq and moq-ffi name the same field differently in libmoq's last release
- Maintainer: `c/moq` (moq-c) and `cpp/moq` were never published (no `c-v*` or `cpp-v*` tag), yet their guides carry `## Unreleased` history, and this Plan asked on 2026-11-29 to fix names in moq-c's route entry. Drop their entries for a single "First release" note?
  - Drop every `## Unreleased` entry for one "First release" note, and link moq-c's libmoq section to `rs/libmoq/MIGRATE.md` instead of copying it (Recommended) - no user can migrate from an API no release had, and one copy of libmoq's guide can't drift
  - Keep and fix the entries as the ledger's `c-cpp-obs.md` lists - preserves the history for early adopters building from `main`
- Maintainer: moq-relay's three types below lost `Sync`, and moq-tokio, moq-mux, moq-audio, moq-transcode, and moq-relay lost unwind safety, in ways no caller needs restored: moq-relay's `Cache`, `cluster::Options`, and `auth::Lease` hold `Send`-only boxed futures ([moq-dev/moq#5447](https://github.com/moq-dev/moq/pull/5447), [moq-dev/moq#5282](https://github.com/moq-dev/moq/pull/5282)) and are handed over by value; `moq_tokio::Connection` and `mdns::Discovery`, moq-mux exports and `container::fmp4::Import`, `moq_audio::{Sink, Status}`, `moq_transcode::{Transcoder, Config}`, and `moq_relay::Auth` lost `UnwindSafe`. Document instead of restoring?
  - Document them: wrap in a `Mutex` to share, or `AssertUnwindSafe` for `catch_unwind` (Recommended) - restoring needs `SyncWrapper` cells or unwind-safe bounds on rustls trait objects for no known caller
  - Restore them at the source in [restore-sync](/quest/m3/release/restore-sync.md) - no notes, at that code cost
- Maintainer: `moq_mux::container::Read`, new since moq-mux 0.10.25 and returned by every container read, is not `#[non_exhaustive]`, against `rs/AGENTS.md`'s rule for returned item types. Mark it before the cut?
  - Mark it `#[non_exhaustive]` in [restore-sync](/quest/m3/release/restore-sync.md) (Recommended) - free now since no release had it; otherwise its next variant needs a breaking release
  - Leave it exhaustive - callers match without a wildcard arm
- Maintainer: `release` bounds MSF catalogs at 32 MiB of serialized and resolved `initData` ([moq-dev/moq#9288](https://github.com/moq-dev/moq/pull/9288), a release-only fix), but `main` never got it and shares resolved `initData` instead ([moq-dev/moq#7949](https://github.com/moq-dev/moq/pull/7949)), so the cut drops the bound and a peer-sized catalog parses again. Forward-port the bound?
  - Forward-port a size bound to `main` before the cut, as its own m2 quest (Recommended) - a catalog is peer-controlled, so it needs a bound by design
  - Drop it - accept that the shared `initData` makes the bound unnecessary

## Required

- [Breaking release readiness](/quest/m2/README.md) - all breaking work and the MIGRATE.md convention have landed
- [Restore accidental auto-trait losses](/quest/m3/release/restore-sync.md) - the cut ships no accidental `Sync` loss
