# [M] Rewrite moq-mux catalog, history, pacing, and rate-control cores in native Rattle

## Goal

Move `rs/moq-mux/src/catalog/{claim,consumer,data,entry,estimate,format,hang,history,interval,producer,retained,schedule,select,stream,timebase,tracks,wait,window}` (outside `catalog/msf/` owned by `rattle/moq_msf`) and top-level `{allocation,clock,estimate,follow,hold,ingest,json,linger,pace,rate,report,select,source,start,stats,sync}` (delegating `estimate.rs`/`sync.rs` to `rattle/playout_clock`) into a `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_mux_catalog`), emit via `rs/moq-mux/build.rs` (`snek`/`mir2rs` + `snek rs materialize` / `snek rs verify-package`), and delete the superseded hand-written Rust modules.

Non-goals: shared container/import pipeline (split into [shared-container-core.md](/quest/0.24/rattle-mux/shared-container-core.md)); `catalog/msf/` selection ([rattle-moq-msf.md](/quest/0.23.x/rattle-moq-msf.md)); `rattle/playout_clock` ([rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)); breaking `rs/moq-mux` public APIs.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former 50+ module `shared-container-and-catalog-core.md` so catalog/history and pacing/rate control land cleanly as their own `[M]` quest.

### Steps

1. **Catalog, history & pacing (`rattle/moq_mux_catalog`):**
   - Port `rs/moq-mux/src/catalog/` (built over `rattle/hang_catalog`) and top-level `{allocation,clock,follow,hold,ingest,json,linger,pace,rate,report,select,source,start,stats}` into `#![never_panics]` `#![total]` native Rattle, proving bounded history/window/retained-track maps and monotonic rate/pacing bounds in 64-bit MIR.
   - Delegate `estimate.rs` and `sync.rs` directly to `rattle/playout_clock` ([rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)) so zero duplicate estimator/sync code remains.
2. **Cutover & verification:**
   - Emit via `rs/moq-mux/build.rs`, delete superseded hand-written Rust modules, document proven-vs-tested boundaries in `rs/moq-mux/README.md`, upload MIR via `snek upload`, and verify `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-mux`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle catalog, history, and pacing state machines with 64-bit MIR proofs

## Required

- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring
- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - provides `rattle/playout_clock` replacing `estimate.rs` and `sync.rs`
- [Consolidate hang catalog validation and frame framing into single-source rattle/hang_catalog](/quest/0.24/rattle-hang-catalog.md) - catalog validation foundation used by `rattle/moq_mux_catalog`

## Related

- [Rewrite shared moq-mux container producer, consumer, and import pipeline in native Rattle](/quest/0.24/rattle-mux/shared-container-core.md) - sibling `moq-mux` container pipeline migration

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
