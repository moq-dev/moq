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
losses it found accidental were restored by
[moq-dev/moq#10183](https://github.com/moq-dev/moq/pull/10183).

The delta pass, once m2 has landed:

- Audit the breaks merged after `18ec1af051` the same way (each ledger
  file's brief is its `## Disposition` shape), and amend the ledger entries
  they overturn. Each ledger file's "Notes for the cut" names the entries
  open m2 work will touch, notably
  `net-and-clock` (`moq_net::time` to
  `clock`, `Versions`, `Error` variants, `@moq/clock` `until()`), the
  kodecs crate moves to
  `kodecs-<codec>` names (`kopus`, `moq-v4l`, `moq-nvenc`, the RTMP module;
  the finished [kodecs](https://github.com/moq-dev/moq/blob/326b407b560d8cbdfafae1b7416aadc0ddf24f41/quest/m2/kodecs/README.md) epic maps old to new), and kio: if kio 0.7.0
  publishes before the cut, kio's baseline becomes 0.7.0.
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
  format limits. Also update [the upgrade guide](/doc/setup/upgrade.md) for two
  gaps from [moq-dev/moq#10211](https://github.com/moq-dev/moq/issues/10211):
  (a) clarify under the `**Grants are prefixes.**` bullet that exact-only `foo` grants must
  be audited or isolated before upgrading verifiers (since bare `foo` widens to
  its subtree and prefixes have no exact-only syntax), and (b) add a
  `moq-archive` v1->v2 bullet noting v1-reader retention / fresh-v2-prefix
  rollout alongside `migrate-0.22/formats.md`. Delete `/migrate-0.22/` in the same PR.
- Re-run the API-diff report (`just api-diff`) on the cut's head and read the diff of the
  hand-written binding wrappers (`py/moq-rs`, `kt/moq`, `dart/moq`,
  `go/wrapper`, `swift`, `cpp/moq`, `cpp/obs`) and of each binary's flags,
  env vars, config keys, NixOS options, and GStreamer properties by hand, for
  the delta. Add this manual pass to RELEASE.md's Releases section, which
  already names the other sources.
- Compile-check the code in every `MIGRATE.md` section the cut ships against
  the candidate. Nothing else builds it, and the ledger's code was written
  without building.
- Before writing the moq-mux and libmoq sections, confirm
  [moq-dev/moq#10084](https://github.com/moq-dev/moq/pull/10084) has merged
  (`container::Read` `#[non_exhaustive]`, the libmoq `kind` aliases). The
  ledger's notes describe both as shipping, so the cut waits for it.
- Required by the cut, after m2's breaking work has landed.

The landed-so-far pass's open questions (the ledger's `## Decisions` sections match):

- Decided 2026-12-01 (maintainer, /quest-run): ✅ keep `EXPIRED_AUTH_TOKEN` (`0x18`) and `MALFORMED_AUTH_TOKEN` (`0x16`) on every version, and document in the upgrade guide that clients must upgrade to stop redialing on a refused token ([moq-dev/moq#6612](https://github.com/moq-dev/moq/pull/6612)); the upgrade guide now says so, and says that an upgraded client still redials after a session it established closes, until the refused credential (a URL `?jwt=` first) is replaced (rejected: sending `UNAUTHORIZED` to older clients).
- Decided 2026-12-01 (maintainer, /quest-run): ✅ accept moq-ffi's lost CMAF passthrough and point binding users at `Import::with_cmaf(true)` or `moq import fmp4 --cmaf` (rejected: restoring it in moq-ffi).
- Decided 2026-12-01 (maintainer, /quest-run): ✅ restore libmoq compatibility for [moq-dev/moq#9923](https://github.com/moq-dev/moq/pull/9923) and [moq-dev/moq#9965](https://github.com/moq-dev/moq/pull/9965): `moq_video_encoder_kind`, `MOQ_VIDEO_ENCODER_KIND_*`, `moq_video_encoder_output.kind`, and `moq_datagram.sequence` come back as deprecated aliases, so libmoq stays additive (rejected: accepting both breaks). Superseded for `moq_datagram.sequence` by the next line, which drops that alias. The `kind` aliases land in [moq-dev/moq#10084](https://github.com/moq-dev/moq/pull/10084), and the libmoq notes say so.
- Decided 2026-12-01 (maintainer, /quest-run): ✅ drop the sequence alias (rejected: keep it deprecated, which compiles and silently miscounts loss), [moq-dev/moq#10084](https://github.com/moq-dev/moq/pull/10084). A 0.6 caller reading `moq_datagram.sequence` gets a compile error, and the libmoq note points it at `timestamp`.
- Decided 2026-12-01 (maintainer, /quest-run): ✅ `c/moq` and `cpp/moq` each get one "First release" note, and moq-c links to libmoq's guide instead of copying it (rejected: keeping per-change entries).
- Decided 2026-12-01 (maintainer, /quest-run): ✅ document the `Sync` losses of moq-relay's `Cache`, `cluster::Options`, and `auth::Lease`, and the `UnwindSafe` losses (moq-tokio, moq-mux, moq-audio, moq-transcode, moq-relay), without restoring them (rejected: folding them into restore-sync).
- Decided 2026-12-01 (maintainer, /quest-run): ✅ mark `moq_mux::container::Read` `#[non_exhaustive]` before the cut, in its own PR on `main` (rejected: leaving it exhaustive). [moq-dev/moq#10084](https://github.com/moq-dev/moq/pull/10084) lands it.
- Decided 2026-12-01 (maintainer, /quest-run): ✅ forward-port an MSF catalog size limit to `main` before the cut as an m2 quest, msf-catalog-limit ([#10101](https://github.com/moq-dev/moq/pull/10101)) (rejected: m3 after the cut).

## Required

- [Breaking release readiness](/quest/m2/README.md) - all breaking work and the MIGRATE.md convention have landed
