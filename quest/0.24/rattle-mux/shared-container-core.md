# [M] Rewrite shared moq-mux container producer, consumer, and import pipeline in native Rattle

## Goal

Move the shared format-agnostic container and import modules in `rs/moq-mux/src/` (`container/{producer,consumer,group,loc,legacy,raw,rotation,join,merge,auto,declared,cts,decode,export,input,lang,name,source,writer}` and `import/{container,format,init,track}`) into a modular `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_mux_container`), emit it via `rs/moq-mux/build.rs` (`snek`/`mir2rs` + `snek rs materialize` / `snek rs verify-package`), and delete the superseded hand-written Rust container state machines.

Non-goals: format-specific bridges (owned by `fmp4-bridge.md`, `ts-bridge.md`, `mkv-and-flv-bridges.md`, `bitstream-and-text-mux.md`); catalog, pacing, rate, and top-level orchestration (split into [catalog-and-pacing-core.md](/quest/0.24/rattle-mux/catalog-and-pacing-core.md)); `jitter.rs` ([rattle-moq-jitter.md](/quest/0.23.x/rattle-moq-jitter.md)); breaking `rs/moq-mux` public APIs.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former 50+ module `shared-container-and-catalog-core.md` so the shared container/import pipeline and catalog/pacing cores each fit honestly in one `[M]` PR.

### Steps

1. **Shared container pipeline (`rattle/moq_mux_container`):**
   - Port `rs/moq-mux/src/container/{producer,consumer,group,loc,legacy,raw,rotation,join,merge,auto,declared,cts,decode,export,input,lang,name,source,writer}` and `src/import/` into `#![never_panics]` `#![total]` native Rattle, proving bounded buffering (`producer/buffering.rs`), monotonic group/CTS math, and clean teardown across cancel/close in 64-bit Rattle MIR.
2. **Cutover & verification:**
   - Emit via `rs/moq-mux/build.rs`, delete superseded hand-written Rust modules, document proven-vs-tested boundaries in `rs/moq-mux/README.md`, upload MIR via `snek upload`, and verify `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-mux`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle shared container state machines and 64-bit MIR proofs

## Required

- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring

## Related

- [Rewrite moq-mux catalog, history, pacing, and rate-control cores in native Rattle](/quest/0.24/rattle-mux/catalog-and-pacing-core.md) - sibling `moq-mux` catalog and pacing migration

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
