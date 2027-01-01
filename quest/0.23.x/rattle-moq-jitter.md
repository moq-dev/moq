# [M] Graduate moq_jitter from kixel-ai/snek into native Rattle

## Goal

Graduate `rattle/moq_jitter` and `rattle/jitter_{clock,engine,steer,store}` (5 crates, zero external deps) from `kixel-ai/snek` into `moq-dev/moq/rattle/` (reconciling `#13364`, `#13972`, `#14631`, `#14691`, and `#14855`), back `rs/moq-mux/src/jitter.rs` with the proven native Rattle core via a std-only zero-`build-dep` `build.rs` (`snek rs emit` + publish-time `snek rs materialize` / `snek rs verify-package`), and migrate unique jitter regression vectors from `parity/mux` into permanent `rs/moq-mux` tests with no breaking public API changes (`version.json` `phase = "additive"`).

Non-goals: graduating `rattle/moq_mux_core` (`fmp4`, `edit`, `annexb`, `av1`, `time`), dropped by 2026-12-29 maintainer decision because already-published upstream native-Rattle `kodecs-mp4 0.2.0` ([Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md)) and `kodecs-h264 0.9.0` supersede `fmp4`/`edit`/`annexb` (`AGENTS.md`: prefer `kodecs-*`), avoiding duplicate Rattle codecs, cross-repo `[external.rbsp]` lockstep, and `snek-v0.2.0`'s rejection of `avx2 = "leaves"`; touching `js/hang` or browser/native AV playout sync (see [Spike: unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md)); changing `rs/moq-mux` public APIs or wire formats.

## Plan

Imported 2026-12-29 from [#14983](https://github.com/moq-dev/moq/issues/14983).

Decided 2026-12-29 (maintainer, `/quest-import` of [#14983](https://github.com/moq-dev/moq/issues/14983)):

- ✅ Graduate `moq_jitter` alone as `[M]` in `0.23.x` and drop `moq_mux_core` in favor of published upstream `kodecs-mp4 0.2.0` and `kodecs-h264 0.9.0`, retiring `moq_mux_core` in `kixel-ai/snek` onto `kodecs` (rejected: adding a second trimmed `av1`+`timebase` quest; graduating a full `[L]` 2-quest `moq_jitter` + `moq_mux_core` epic; closing `#14983` until `kodecs-mp4.md` and `rattle-playout-spike.md` finish).

### Implementation steps

1. **Import the 5 jitter Rattle crates and reconcile post-`ed17f7d78b` drift:**
   - Copy `rattle/moq_jitter` and `rattle/jitter_{clock,engine,steer,store}` (37 files, zero external deps) from `kixel-ai/snek` into `rattle/`, dropping `snek`-only `[oracle]` and `parity/mux` bench sections.
   - Reconcile all post-`ed17f7d78b` drift across `.rt`, `specs/`, and `proofs/`:
     - `#13364` (`ffc096c4ad`): missing `resized` (`rs/moq-mux/src/jitter.rs:80`), `starved` (`rs/moq-mux/src/jitter.rs:2736`), and `poll_starved` (`rs/moq-mux/src/jitter.rs:2748`), omitted in `kixel-ai/snek`'s `rattle/moq_jitter/README.md:31`.
     - `#13972` (`4bff717746`): zero-delay decode-time `Merge` mode (`Buffer::merging`, `Engine::merging`, `merges`, `hold_merge`, `merge_held` in `rs/moq-mux/src/jitter.rs`).
     - `#14631` (`b2ba25e9d6`): `pub Ready::bytes` budget tracking for bounded MPEG-TS export (`rs/moq-mux/src/jitter.rs`).
     - `#14691` (`d27c8cf705`): sub-linear clock-acquisition helper (`rs/moq-mux/src/jitter/acquire.rs`, 181 LOC).
     - `#14855` (`7fa2f3a2fa`): stale pending group shedding in `rs/moq-mux/src/jitter.rs`.
2. **Back `rs/moq-mux/src/jitter.rs` and wire build/packaging:**
   - Route `rs/moq-mux/src/jitter.rs` through the generated `moq_jitter` core while keeping all callers green (`rs/moq-mux/src/container/{mkv,flv,fmp4,ts}/export.rs`, `rs/moq-mux/src/container/source.rs:273,713`, `rs/moq-mux/src/error.rs:281-287`) with zero breaking public API changes (`just api-diff --deny`).
   - Add a std-only zero-`build-dep` `rs/moq-mux/build.rs` invoking `snek rs emit` in Git checkouts and switching to `rattle_packaged` when materialized `src/generated/` is present in published `.crate` tarballs or `docs.rs` (`.gitignore` `rs/moq-mux/src/generated/`).
   - Register `rs/moq-mux` in `.github/workflows/release-rs.yml` / `rs/manual.just` (`snek rs materialize` / `snek rs verify-package`), matching the packaging pipeline established by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md).
   - Update offline Nix packaging (`nix/crates.nix`), CI/local dispatch (`sh/dispatch.sh`, `sh/dispatch.d/{rust,rattle}.sh`), and `quest.toml` inputs so edits under `rattle/{moq_jitter,jitter_*}` trigger `rs/moq-mux` checks.
3. **Migrate parity vectors, document trust boundary, and verify:**
   - Migrate unique jitter regression vectors from `kixel-ai/snek`'s `parity/mux/` into permanent `rs/moq-mux` tests (alongside `rs/moq-mux/src/jitter/test.rs`).
   - Document the proven-vs-tested trust boundary (64-bit MIR proven; `mir2rs`, `rustc`, `kio` waiter/clock bindings, and export tests tested) in `rs/moq-mux/README.md`.
   - Verify `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just api-diff --deny`, and `just ci`.
   - Coordinate with `kixel-ai/snek`'s `quest/m14/retire-wave1/retire-moq-mux.md` once landed on `main` so `snek` retires `moq_jitter`/`jitter_*` and drops `moq_mux_core` onto `kodecs`.

Public API: none. Wire: none.

## Closes

- [#14983](https://github.com/moq-dev/moq/issues/14983)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - establishes the std-only `build.rs`, `release-rs.yml` materialization, and `snek rs verify-package` pipeline
- [Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md) - upstream `kodecs-mp4` adoption superseding dropped `rattle/moq_mux_core`
- [Spike: unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - separate browser/native AV playout and sync evaluation

## Hosts

- linux - proving Rattle MIR and running `snek rs verify-package` with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
