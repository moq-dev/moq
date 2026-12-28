# [M] Graduate kixel_route, kixel_relay, and kixel_node Rattle crates into moq

## Goal

Move the proven sans-IO path-vector routing Rattle crates (`rattle/kixel_route`, `rattle/kixel_relay`, and `rattle/kixel_node`, plus any transitive helper crates in their `snek.toml` `deps` not already graduated by `moq-auth-rattle` or Wave 1) canonically from `kixel-ai/rattle2` into `moq-dev/moq`'s `rattle/` directory, reconcile any drift against `rs/kixel-net/src/route/*` and `rs/kixel-net/src/goaway.rs` on `main`, pass `snek prove --check` on Linux (`x86_64` and `aarch64`), and upload content-addressed MIR objects to `https://mir.moq.dev`.

Non-goals: cutting `rs/kixel-net` over to the graduated Rattle crates yet, implementing `kixel-00-wip` link control or `Service::MoqPush` codecs/drivers (handled by sibling child quests in this epic), or editing `kixel-ai/rattle2` directly (file a follow-up retirement issue there once this PR lands).

## Plan

Follows the canonical graduation pattern established by [Move kio, paths, and kixel_net Rattle foundation crates into moq](/quest/0.23.x/moq-auth-rattle/foundation-crates.md) and [Graduate base moq_track, moq_session, and moq_ietf_session Rattle crates into moq](/quest/0.24/rattle-sansio-sessions/graduate-base-cores.md):

- **Copy canonical sources and drop `rattle2`-only harness metadata:**
  - Copy `src/`, `specs/`, `proofs/`, `snek.toml`, and text-only `mir/{program.sha256,interface.txt,sources.sha256}` (never `.mir.zst` blobs) for `kixel_route`, `kixel_relay`, `kixel_node`, and any transitive dependency crate in their `snek.toml` `deps` not already present under `rattle/` (reusing `rattle/{kio,paths,kixel_net}` from `moq-auth-rattle` and `rattle/rangemap` from Wave 1 so no crate is duplicated across repositories).
  - Drop `rattle2`-only `[oracle]` external-checkout paths and `parity/*` bench harness entries in favor of in-tree drift pins and permanent regression tests under `moq-dev/moq`, adding the tracked `rs/kixel-net/src/{route,goaway.rs}` paths to `sh/dispatch.sh`'s `rattle` scope so edits to hand-written `rs/kixel-net` cannot silently drift from `rattle/`.
- **Reconcile drift against `rs/kixel-net` on `main`:**
  - Diff `rs/kixel-net/src/route/{mod.rs,node.rs,node/,prefix.rs,reader.rs,relay.rs,relay/}` and `rs/kixel-net/src/goaway.rs` against `rattle2`'s frozen pins when this quest starts and reconcile any intervening changes (including `0.23` updates from [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md), such as `#[non_exhaustive]` `kixel_net::route::node::Attr` or multi-service `route::Node` changes if landed on `main`, and `goaway::{GoingAway, Draining, Protocol}` drain/liveness transitions).
  - Migrate unique regression vectors and `klaw` scenes for `kixel_route`, `kixel_relay`, and `kixel_node` into permanent in-tree tests under `moq-dev/moq` so nothing is lost when `kixel-ai/rattle2` retires its shadow copies.
- **Prove, upload MIR, and verify:**
  - Verify `rattle/kixel_route/snek.toml`, `rattle/kixel_relay/snek.toml`, `rattle/kixel_node/snek.toml`, and every transitive crate pass `#![never_panics]`, `#![total]`, and `snek prove --check` on Linux (`x86_64` or `aarch64`).
  - Upload any missing content-addressed MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`) and confirm `snek upload --check`, a clean-cache `snek fetch`, and `just ci` pass.
  - Document the explicit trust boundary (Rattle proves 64-bit MIR only; `mir2rs`, `klaw`, ASan/Miri, and `rs/kixel-net` parity tests remain tested only).
  - File a follow-up issue in `kixel-ai/rattle2` to retire the evacuated `kixel_route`/`kixel_relay`/`kixel_node` shadow ports and repoint any remaining `rattle2` dependents via `[external.*]` pins.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rattle2: Wave 1 graduation ([`quest/m14/retire-wave1/README.md`](https://github.com/kixel-ai/rattle2/blob/main/quest/m14/retire-wave1/README.md)) completes so shared `rattle/rangemap` lives canonically in `moq-dev/moq`, and `rattle/{kixel_route,kixel_relay,kixel_node}` are ready to evacuate from `kixel-ai/rattle2`. Check that `quest/m14/retire-wave1/README.md` is retired in `kixel-ai/rattle2`, `rattle/rangemap/snek.toml` exists on `moq-dev/moq` `main`, and `rattle/{kixel_route,kixel_relay,kixel_node}/snek.toml` exist on `kixel-ai/rattle2` `main`.

## Related

- [Port kixel-00-wip link control and Service::MoqPush (PUBLISH) to native Rattle](https://github.com/moq-dev/moq/issues/14679) - parent tracking issue (closed by this epic's `README.md`)
- [Move kio, paths, and kixel_net Rattle foundation crates into moq](/quest/0.23.x/moq-auth-rattle/foundation-crates.md) - canonical template for moving Rattle crates into `moq-dev/moq`
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - Vertical Slice #2 prerequisite (inherited from this epic's `README.md`)
- [Graduate base moq_track, moq_session, and moq_ietf_session Rattle crates into moq](/quest/0.24/rattle-sansio-sessions/graduate-base-cores.md) - sibling Wave 1+ graduation quest

## Hosts

- linux - proving graduated Rattle crates and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
