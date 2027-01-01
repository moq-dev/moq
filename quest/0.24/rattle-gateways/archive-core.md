# [M] Graduate moq_archive from kixel-ai/snek into native Rattle

## Goal

Graduate `kixel-ai/snek`'s proven `#![never_panics]` `#![total]` `rattle/moq_archive` and `rattle/moq_archive_objects` crates (object key encoding/parsing, case-folding uniqueness, object table bounds, index monotonicity, hole/skip semantics, budgeted loader, cut recorder, and write-ordering model) into `moq-dev/moq/rattle/`, reconcile post-`08e77e1a` drift (including streaming resume, budget accounting, and `FetchHandler` integration), cut `rs/moq-archive` over via `snek`/`mir2rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), and delete the superseded hand-written Rust layout/index/loader/recorder implementation.

Non-goals: replacing `object_store` async cloud/FS I/O here (handled in [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md) once `kixel-ai/snek#953` S3 SigV4 lands); changing the archive on-disk/object layout or breaking `rs/moq-archive` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ graduate `kixel-ai/snek`'s proven `rattle/moq_archive` + `rattle/moq_archive_objects` directly into `moq-dev/moq` and cut `rs/moq-archive` over via `mir2rs` (rejected: leaving `rs/moq-archive` in Rust; rewriting archive proofs from scratch).

### Steps

1. **Import and reconcile `rattle/moq_archive` + `rattle/moq_archive_objects`:**
   - Copy both crates from `kixel-ai/snek/rattle/` into `moq-dev/moq/rattle/`, dropping `snek`-only `[oracle]` / `parity/archive` harness sections and migrating unique regression vectors from `parity/archive` into permanent `rs/moq-archive` tests.
   - Reconcile all `rs/moq-archive` changes landed since `08e77e1a` (`archive-budget-accounting-and-resume-bounds`, `archive-resume`, `archive-scan`, `archive-stream`, `FetchHandler` pull cursor, `poll_peek_frame` reservation) into the `.rt` sources, `specs/`, and `proofs/`.
2. **Wire `rs/moq-archive` cutover and packaging:**
   - Add std-only zero-`build-dep` `rs/moq-archive/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route `rs/moq-archive/src/{layout,path,info,consumer,producer}` logic through the generated core, and keep only the thin `object_store::ObjectStore` async I/O adapter in Rust until [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md).
   - Delete superseded hand-written Rust layout/index/table/skip/budget logic and update `nix/`, `sh/dispatch.d/`, `quest.toml`, and `rs/moq-archive/README.md` (proven-vs-tested trust boundary).
3. **Verify:** Run `snek prove --check`, `snek upload`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-archive`, `just api-diff --deny`, and `just ci`, and notify `kixel-ai/snek` to retire its frozen `moq_archive` / `moq_archive_objects` shadow ports.

Public API: none. Wire: none.

## Role

- advice - native Rattle graduation, 64-bit MIR proofs, and `mir2rs` cutover

## Related

- [Resume streaming from an in-progress archive without re-scanning](/quest/0.24/archive-resume.md) - archive resume semantics to reconcile if landed before graduation
- [Stream archive objects while writing](/quest/0.24/archive-stream.md) - archive streaming semantics to reconcile if landed before graduation
- [Replace axum, reqwest, object_store, and serde_json in moq-auth, moq-hls, moq-archive, and moq-webrtc with native Rattle I/O](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md) - retires `object_store` once native Rattle S3/FS lands

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
