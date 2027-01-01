# [M] Rewrite shared moq-mux container, import, catalog, and pacing cores in native Rattle

## Goal

Move the remaining shared, format-agnostic modules in `rs/moq-mux/src/` - `container/{producer,consumer,group,loc,legacy,raw,rotation,join,merge,auto,declared,cts,decode,export,input,lang,name,source,writer}`, `import/{container,format,init,track}`, `catalog/{claim,consumer,data,entry,estimate,format,hang,history,interval,producer,retained,schedule,select,stream,timebase,tracks,wait,window}`, and top-level `{allocation,clock,estimate,follow,hold,ingest,json,linger,pace,rate,report,select,source,start,stats,sync}` (coordinating `estimate.rs`/`sync.rs` with `rattle/playout_clock` and `catalog/msf/` with `rattle/moq_msf`) - into modular `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_mux_container`, `rattle/moq_mux_catalog`), emit them via `rs/moq-mux/build.rs` (`snek`/`mir2rs` + `snek rs materialize` / `snek rs verify-package`), and delete the superseded hand-written Rust state machines.

Non-goals: duplicating format-specific container bridges (owned by [fmp4-and-ts-bridges.md](/quest/0.24/rattle-mux/fmp4-and-ts-bridges.md) and [mkv-flv-and-text-mux.md](/quest/0.24/rattle-mux/mkv-flv-and-text-mux.md)), `jitter.rs` (owned by [rattle-moq-jitter.md](/quest/0.23.x/rattle-moq-jitter.md)), `catalog/msf/` selection (owned by [rattle-moq-msf.md](/quest/0.23.x/rattle-moq-msf.md)), or `rattle/playout_clock` ([rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)); breaking `rs/moq-mux` public APIs.

## Plan

Added 2027-01-01 (from review of full off-Rust Rattle/snek roadmap): ensures every single module in `rs/moq-mux/src/` has an explicit owner so the `rattle-mux` epic's zero-remaining-Rust closing check is completely covered.

### Steps

1. **Shared container pipeline (`rattle/moq_mux_container`):**
   - Port `rs/moq-mux/src/container/{producer,consumer,group,loc,legacy,raw,rotation,join,merge,auto,declared,cts,decode,export,input,lang,name,source,writer}` and `src/import/` plus `{allocation,clock,follow,hold,ingest,linger,pace,rate,report,select,source,start,stats}` into `#![never_panics]` `#![total]` native Rattle, proving bounded buffering (`producer/buffering.rs`), monotonic group/CTS math, and clean teardown across cancel/close in 64-bit Rattle MIR.
   - Delegate `estimate.rs` and `sync.rs` directly to `rattle/playout_clock` ([rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)) so zero duplicate estimator/sync code remains.
2. **Catalog producer/consumer & history (`rattle/moq_mux_catalog`):**
   - Port `rs/moq-mux/src/catalog/` (all modules outside `catalog/msf/` owned by `rattle/moq_msf`) into `#![never_panics]` `#![total]` native Rattle built over `rattle/hang_catalog`, proving bounded history/window/retained-track maps in 64-bit MIR.
3. **Cutover & verification:**
   - Emit both crates via `rs/moq-mux/build.rs`, delete superseded hand-written Rust modules, document proven-vs-tested boundaries in `rs/moq-mux/README.md`, upload MIR via `snek upload`, and verify `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-mux`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle shared container/catalog state machines and 64-bit MIR proofs

## Required

- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring
- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - provides `rattle/playout_clock` replacing `estimate.rs` and `sync.rs`
- [Consolidate hang catalog validation and frame framing into single-source rattle/hang_catalog](/quest/0.24/rattle-hang-catalog.md) - catalog validation foundation used by `rattle/moq_mux_catalog`

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
