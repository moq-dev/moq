# [XS] Rewrite moq-mux, hang, moq-msf, moq-json (JS), and moq-stats cores in native Rattle

## Goal

Move all remaining media container orchestration, codec bitstream framing, catalog/text parsing, JSON/MSF JS mirrors, and stats aggregation across `rs/moq-mux` (~203k LOC), `rs/hang`, `rs/moq-msf`, `js/msf`, `js/json`, and `rs/moq-stats` into proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/`), published to `crates.io` via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`) and npm via `snek js` (`mir2llvm` `wasm32`), retiring third-party Rust parsers (`mp4-atom`, `ebml-iterable`, `scuffle-av1`, `roxmltree`, `bitstream-io`) and deleting hand-written Rust/TS mirrors.

Once all eight child quests merge, verify combined proofs (`snek prove --check`, `snek upload --check`), offline `.crate` materialization (`snek rs verify-package`), zero remaining hand-written Rust protocol/container/framing logic in `rs/{moq-mux,hang,moq-msf,moq-json,moq-stats}`, and delete this epic `README.md`.

Non-goals: duplicating codecs or container parsers already owned by `moq-dev/kodecs` (`kodecs-{mp4,mpegts,flv,h264,h265,opus,aac}` - consume them via `[external]` Rattle deps or thin `mir2rs` boundaries); moving `moq-mux/src/jitter.rs` (owned by [rattle-moq-jitter.md](/quest/0.23.x/rattle-moq-jitter.md)) or `hang` catalog validation (owned by [rattle-hang-catalog.md](/quest/0.24/rattle-hang-catalog.md)); changing published container or catalog wire formats.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap) and re-split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ split the 174k-LOC `moq-mux` and metadata Rust surfaces into eight honest parallel `[S]`/`[M]` quests in `0.24` so every module in `rs/moq-mux/src/` and every media metadata crate has an explicit native Rattle owner sized for one reviewable PR.

Parallel child quests:

1. [fmp4-bridge.md](/quest/0.24/rattle-mux/fmp4-bridge.md) (`[M]`): `moq-mux` `container/{fmp4,mp4,isobmff.rs}` import/export state machines in Rattle over `kodecs-mp4`.
2. [ts-bridge.md](/quest/0.24/rattle-mux/ts-bridge.md) (`[M]`): `moq-mux` `container/ts/` import/export state machines and ST 2022-7 RTP/PCR arithmetic proofs (`#15195`) in Rattle over `kodecs-mpegts`.
3. [mkv-and-flv-bridges.md](/quest/0.24/rattle-mux/mkv-and-flv-bridges.md) (`[M]`): `moq-mux` `container/{mkv,flv}` bridges in Rattle over `kodecs-flv`.
4. [bitstream-and-text-mux.md](/quest/0.24/rattle-mux/bitstream-and-text-mux.md) (`[M]`): `moq-mux` `codec/*` bitstream packetizers/depacketizers and `container/{srt,ttml,vtt,text,captions}` parsers in Rattle.
5. [shared-container-core.md](/quest/0.24/rattle-mux/shared-container-core.md) (`[M]`): `moq-mux` shared `container/{producer,consumer,group,loc,legacy,raw,rotation,join,merge,auto,declared,cts,decode,export,input,lang,name,source,writer}` and `import/` modules in Rattle.
6. [catalog-and-pacing-core.md](/quest/0.24/rattle-mux/catalog-and-pacing-core.md) (`[M]`): `moq-mux` `catalog/` and top-level pacing/rate/estimate/sync modules in Rattle.
7. [hang-streaming-and-msf-json.md](/quest/0.24/rattle-mux/hang-streaming-and-msf-json.md) (`[M]`): remaining `rs/hang` (`catalog/{consumer,json,root,ext}`, `snapshot`, `stats`, `thumbnail`, `echo`), `rs/moq-msf` JSON/base64/CMAF glue + `js/msf`, and `js/json` (`@moq/json`) in Rattle.
8. [moq-stats-core.md](/quest/0.24/rattle-mux/moq-stats-core.md) (`[S]`): `rs/moq-stats` counter aggregation, epoch windowing, and MoQ produce/consume framing in Rattle.

Public API: none (internal engine cutovers preserving public APIs unless noted in a breaking cycle). Wire: none.

## Related

- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - already moves `rs/moq-mux/src/jitter.rs` to Rattle
- [Graduate moq_msf from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-msf.md) - Stage 1 validation graduation for `rs/moq-msf`
- [Graduate rattle/moq_json for rs/moq-json and close flat-block delta gap](/quest/0.23.x/rattle-moq-json-spike.md) - Rust `moq-json` cutover
- [Consolidate hang catalog validation and frame framing into single-source rattle/hang_catalog](/quest/0.24/rattle-hang-catalog.md) - `hang` catalog/frame/health consolidation
- [Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md) - upstream Rattle `kodecs-mp4` container foundation

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
