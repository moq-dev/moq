# [M] Graduate base moq_track, moq_session, and moq_ietf_session Rattle crates into moq

## Goal

Move the already-proven base sans-IO track and session Rattle crates from `kixel-ai/rattle2` (`rattle/moq_track`, `rattle/moq_session` including `ranges-asked-feed`, `rattle/moq_ietf_session` including `SETUP`, `GOAWAY`, `REQUEST_UPDATE`, and `PUBLISH_NAMESPACE`/`SUBSCRIBE_NAMESPACE`/`SUBSCRIBE_TRACKS`/`PUBLISH` from [kixel-ai/rattle2#536](https://github.com/kixel-ai/rattle2/pull/536), plus all transitive `track_*`, `session_*`, `lite_*`, `ietf_*`, `moq_*`, `kixel_*`, `slab_store`, `range_checks`, and `wants_checks` crates in their `snek.toml` `deps` not already graduated by `moq-auth-rattle` or Wave 1) canonically into `moq-dev/moq`'s `rattle/` directory, passing `snek prove --check` on Linux (`x86_64` and `aarch64`), with content-addressed MIR uploaded to `https://mir.moq.dev`.

Non-goals: cutting `rs/moq-net` or `js/net` over to the graduated Rattle crates yet, adding new proofs or IETF state machines (handled by the sibling child quests in this epic), or editing `kixel-ai/rattle2` directly (file a follow-up retirement issue there once this PR lands).

## Plan

Follows the canonical graduation pattern established by [Move kio, paths, and kixel_net Rattle foundation crates into moq](/quest/0.23.x/moq-auth-rattle/foundation-crates.md) and Wave 1 (`rangemap`, `moq_msf`, `moq_json`, `moq_mux_core`, `qmux`):

- **Copy canonical sources and drop `rattle2`-only harness metadata:**
  - Copy `src/`, `specs/`, `proofs/`, `snek.toml`, and text-only `mir/{program.sha256,interface.txt,sources.sha256}` (never `.mir.zst` blobs) for `moq_track`, `moq_session`, `moq_ietf_session`, and every transitive dependency crate in their `snek.toml` `deps` not already present under `rattle/` (reusing `rattle/{kio,paths,kixel_net}` from `moq-auth-rattle` and `rattle/rangemap` from Wave 1 so no crate is duplicated across repositories).
  - Re-check drift against `moq-dev/moq` `main` for any files touched since `rattle2`'s frozen pins and drop `rattle2`-only `[oracle]` external-checkout paths / `parity/*` bench entries in favor of in-tree tests under `moq-dev/moq`.
  - Migrate unique regression vectors and `klaw` scenes for `moq_track`, `moq_session`, and `moq_ietf_session` into permanent in-tree tests so nothing is lost when `kixel-ai/rattle2` retires its shadow copies.
- **Prove, upload MIR, and verify:**
  - Verify `rattle/moq_track/snek.toml`, `rattle/moq_session/snek.toml`, `rattle/moq_ietf_session/snek.toml`, and every transitive crate (`rattle/track_engine`, `rattle/track_subscriber`, `rattle/track_datagrams`, `rattle/session_parts`, `rattle/session_streams`, `rattle/session_tracks`, `rattle/session_wants`, `rattle/session_feed`, `rattle/ietf_requests`, `rattle/ietf_tracks`, `rattle/ietf_namespaces`, `rattle/ietf_publish`, etc.) pass `snek prove --check` on Linux (`x86_64` or `aarch64`).
  - Upload any missing content-addressed MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`) and confirm `snek upload --check`, a clean-cache `snek fetch`, and `just ci` pass.
  - Document the explicit trust boundary (Rattle proves 64-bit MIR only; `mir2rs`, `klaw`, ASan/Miri, and `moq-net` interop remain tested only).
  - File a follow-up issue in `kixel-ai/rattle2` to retire the evacuated shadow ports and repoint any remaining `rattle2` dependents via `[external.*]` pins.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rattle2: Wave 1 graduation ([`quest/m14/retire-wave1/README.md`](https://github.com/kixel-ai/rattle2/blob/main/quest/m14/retire-wave1/README.md)) completes so shared `rattle/rangemap` moves into `moq-dev/moq` once under a single owner before session crates graduate. Check that `quest/m14/retire-wave1/README.md` is retired in `kixel-ai/rattle2` and `rattle/rangemap/snek.toml` exists on `moq-dev/moq` `main`.

## Related

- [Port remaining sans-IO moq-lite and moq-transport (IETF) session state machines directly in moq-dev/moq](https://github.com/moq-dev/moq/issues/14627) - parent tracking issue (closed by this epic's `README.md`)
- [Move kio, paths, and kixel_net Rattle foundation crates into moq](/quest/0.23.x/moq-auth-rattle/foundation-crates.md) - canonical template for moving Rattle crates into `moq-dev/moq`
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - Vertical Slice #2 prerequisite (inherited from this epic's `README.md`)

## Hosts

- linux - proving graduated Rattle crates and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
