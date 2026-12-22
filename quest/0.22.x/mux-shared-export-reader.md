# [L] Share one export reader across FLV, MKV, and fMP4

## Goal

FLV, MKV, and fMP4 exports share one internal `moq-mux` export reader owning `ExportSource` subscriptions, jitter buffering, late-frame/empty-track policies, and track failover/successor matching, leaving each format to supply only its in-band config-change compatibility rule and byte writing.

Non-goals: folding MPEG-TS into this reader (TS has its own PCR schedule and multi-program SI, and [Simplify TS export Program handoff and CLI runner](/quest/0.24/ts-simplify-export.md) covers TS/CLI cleanup separately); changing any public API or container output format.

## Plan

Decided 2026-12-22 (`/quest-import` of [moq-dev/moq#12946](https://github.com/moq-dev/moq/issues/12946)): ✅ consolidate FLV, MKV, and fMP4 onto one internal shared export reader after `#12916` and `#12942` land (so delay and successor logic are not built three times), leaving TS out and bringing fMP4 in as a second step (rejected: folding TS into the same reader; keeping three near-copy export engines).

- **Duplication today**: `fill`, `survive`, and successor selection are near-copies in `rs/moq-mux/src/container/flv/export.rs:530,652,670` and `rs/moq-mux/src/container/mkv/export.rs:551,699,739`, and duplicated again in `rs/moq-mux/src/container/fmp4/export.rs:1411,1441,1470`. Note that [moq-dev/moq#12894](https://github.com/moq-dev/moq/pull/12894) rewrites MKV cluster writing (`mkv/export.rs`); keep cluster encoding inside `mkv/export.rs` so the reader boundary stays independent of container serialization.
- **Step 1: Shared reader for FLV and MKV**:
  - Extract an internal shared export reader module under `rs/moq-mux/src/container/` owning catalog snapshots, `ExportSource` subscriptions, `jitter::Buffer` (including source-sized auto delay and empty-track failure from `#12942`), late-frame/pause handling, and lost/finished successor resolution (`#12916`).
  - Emit typed internal events (`Declare`, `Frame`, `Successor`, `End`) to a container policy/sink boundary where each format supplies only: (a) track selection and in-band config-change compatibility (e.g. FLV accepts same-codec new sequence headers; MKV enforces unchanged track entry/codec private), and (b) container header and media byte writing.
  - Support both single-track/multitrack (FLV) and all-tracks (MKV) binding in one state machine.
- **Step 2: Fold fMP4 onto the shared reader**:
  - Migrate `rs/moq-mux/src/container/fmp4/export.rs` onto the shared catalog reconciliation, `ExportSource` lifecycle, and `survive`/successor core while keeping fMP4's unbuffered path (no jitter buffer on this path) and `mp4` late-joining / departed-track semantics intact, without dead jitter-buffer branches on the fMP4 path.
- **Verification**:
  - Existing FLV, MKV, fMP4, MP4, and RTMP test suites pass with unchanged output.
  - Add cross-format behavioral parity tests exercising identical source scenarios (clean finish + same-codec successor, clean finish + incompatible codec change, mid-stream track failure + replacement, clean video stop without replacement, bursty source delay and empty-track failure) across FLV, MKV, and fMP4.
  - Confirm zero public API or wire change via `just api-diff --deny`.

Public API: none (internal refactor only). Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/13032 to merge, which fixes FLV/RTMP finished-track successor continuation (#12916) before extracting the shared reader

## Required

- [Size default export delay from source jitter and fail empty tracks](/quest/0.22.0/mux-export-source-delay.md) - settles source-sized delay and empty-track failure policy before consolidating the three exporters

## Closes

- [#12946](https://github.com/moq-dev/moq/issues/12946)

## Related

- [Simplify TS export Program handoff and CLI runner](/quest/0.24/ts-simplify-export.md) - separate TS/CLI runner cleanup; TS stays outside this shared reader
