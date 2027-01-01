# [M] Graduate moq_msf from kixel-ai/snek into native Rattle

## Goal

Graduate `rattle/moq_msf` from `kixel-ai/snek` into `moq-dev/moq/rattle/moq_msf` (reconciled with `#13671` and `#13979`), back `rs/moq-msf`'s init-data, limit, and enum validation rules and `rs/moq-mux/src/catalog/msf/`'s track-selection and placement logic with one proven native Rattle core emitted by `rs/moq-msf` via a std-only zero-`build-dep` `build.rs` (`snek rs emit` + publish-time `snek rs materialize` / `snek rs verify-package`), and migrate unique `parity/msf` regression vectors into permanent Rust tests with no breaking public API changes (`version.json` `phase = "additive"`).

Non-goals: cutting `js/msf` over or moving JSON, base64, codec, and CMAF-`moov` glue out of Rust in this `0.23.x` additive step (tracked next in [hang-streaming-and-msf-json.md](/quest/0.24/rattle-mux/hang-streaming-and-msf-json.md)); changing `rs/moq-msf`'s wire format or breaking published public APIs.

## Plan

Imported 2026-12-29 from [#14981](https://github.com/moq-dev/moq/issues/14981).

Decided 2026-12-29 (maintainer, `/quest-import` of [#14981](https://github.com/moq-dev/moq/issues/14981)):

- ✅ Graduate `rattle/moq_msf` covering both `rs/moq-msf` and `rs/moq-mux/src/catalog/msf/` via one Rattle core emitted by `rs/moq-msf` (rejected: narrowing `rattle/moq_msf` to `rs/moq-msf` alone; closing `#14981` No-Go).

### Implementation steps

1. **Import `rattle/moq_msf` and reconcile post-`b4a2b70402` drift:**
   - Copy `rattle/moq_msf` (16 files, `deps = ["kixel_net"]`, reusing `moq`'s byte-identical `rattle/kixel_net/src/path.rt`) from `kixel-ai/snek` into `rattle/moq_msf/`, dropping `snek`-only `[oracle]` and `parity/msf` bench sections.
   - Update `.rt` sources, `specs/`, and `proofs/` for drift landed since `b4a2b70402`:
     - `#13671` (`8880555917`): 32 MiB (`MAX_INIT_BYTES`) resolved `initData` write cap alongside deserialize validation (`rs/moq-msf/src/lib.rs:37-44,537-718`, specifically `Serialize` at `:568-569`, `Deserialize` at `:645-651`, and `check_init_bytes` at `:710-718`).
     - `#13979` (`70a6086343`): `NotNull`, `Safe` (`<= 2^53 - 1`), and `Pid` (`1..=8190`) rules (`rs/moq-msf/src/lib.rs:410-471`) and track-listing/placement parity (`rs/moq-mux/src/catalog/msf/mod.rs:15-26` `names_catalog`, `rs/moq-mux/src/catalog/msf/consumer.rs:201-551` `convert` and track selection/placement; note async `history()` at `:46`, `poll_next_held` at `:109`, and `poll_caught_up` at `:148` from `#14019` stay in Rust).
2. **Wire single-core emission, `crates.io`/Nix packaging, and `rs/moq-mux` consumption:**
   - Add a std-only zero-`build-dep` `rs/moq-msf/build.rs` invoking `snek rs emit` in Git checkouts and switching to `rattle_packaged` when materialized `src/generated/` is present in published `.crate` tarballs or `docs.rs` (`.gitignore` `rs/moq-msf/src/generated/`).
   - Register `rs/moq-msf` in `.github/workflows/release-rs.yml` / `rs/manual.just` (`snek rs materialize` / `snek rs verify-package`), matching the packaging pipeline established by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md).
   - Update offline Nix packaging (`nix/crates.nix`), CI/local dispatch (`sh/dispatch.sh`, `sh/dispatch.d/{rust,rattle}.sh`), and `quest.toml` inputs so edits under `rattle/moq_msf/` trigger `rs/moq-msf` and `rs/moq-mux` checks.
   - Route `rs/moq-msf`'s init-data, limit, and enum validation rules through the generated core while keeping JSON (`serde_json`), base64, codec, and CMAF-`moov` parsing in Rust.
   - Expose a narrow additive/internal helper surface from `rs/moq-msf` (with no breaking API changes) so `rs/moq-mux/src/catalog/msf/` consumes the same single generated core rather than emitting a second copy.
3. **Migrate parity vectors, document trust boundary, and verify:**
   - Migrate unique regression vectors from `kixel-ai/snek`'s `parity/msf` into permanent Rust tests beside `rs/moq-msf/fixtures/catalog-parity.json` and `rs/moq-mux/src/catalog/msf/consumer/test/parity.rs`.
   - Document the proven-vs-tested trust boundary (64-bit MIR proven; `mir2rs`, `rustc`, JSON/base64/codec/CMAF adapters, and host tests tested) in `rs/moq-msf/README.md`.
   - Verify `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just api-diff --deny`, and `just ci`.
   - Landing on `main` unblocks `kixel-ai/snek`'s `quest/m14/retire-wave1/retire-moq-msf.md` to retire its frozen shadow port.

Public API: additive (optional helper surface for `rs/moq-mux` if needed; no breaking changes, verified by `just api-diff --deny`). Wire: none.

## Closes

- [#14981](https://github.com/moq-dev/moq/issues/14981)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - establishes the std-only `build.rs`, `release-rs.yml` materialization, and `snek rs verify-package` pipeline
- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.24/moq-auth-rattle/rs-cutover.md) - parallel Rust-first native Rattle graduation precedent

## Hosts

- linux - proving Rattle MIR and running `snek rs verify-package` with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
